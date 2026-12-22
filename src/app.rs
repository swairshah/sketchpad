//! The notebook: an endless sheet of warm paper. You type in a vim editor at
//! the bottom, draw anywhere with the pen, and a pi-durable agent answers
//! inline with typeset markdown, highlighted code, svg diagrams and
//! hand-drawn sketches. A checkpoint rail on the left maps the conversation;
//! the tools hide behind a floating button you can drag anywhere.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    hash::{Hash, Hasher},
    path::PathBuf,
    rc::Rc,
    sync::mpsc::{Receiver, Sender},
    time::{Duration, Instant, SystemTime},
};

use gpui::{
    Animation, AnimationExt, AnyElement, Bounds, Context, CursorStyle, FocusHandle, Font,
    FontStyle, FontWeight, Hsla, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    Pixels, Render, ScrollWheelEvent, SharedString, StyledText, TextLayout, TextRun, Timer, UnderlineStyle, Window,
    canvas, div, font, img, point, prelude::*, pulsating_between, px, rgb, rgba,
};
use serde_json::{Value, json};

use crate::{
    book,
    code,
    dictation,
    diff,
    durable::{FromAgent, ToAgent},
    export::{self, Figure},
    ink::{self, History, Sample, Stroke, Tool},
    input::InputEvent,
    timeline::{Kind, Recap},
    ipc::{Command, Request},
    markdown::{self, Block as Md, Rich},
    notebook::{self, Block, Checkpoint, Notebook, Part, Skill, SkillMap},
    terminal::{self, Terminal},
    ops::{self, Note, Ops},
    theme::{self, mono, sans, serif},
    ui::{self, Action, COLORS, Dock, Layout, Rect},
    vim::{self, Editor, Mode},
};

// syncpi's typography, in whatever families `:config` picked.
// The bundled static fonts name each weight as its own family.
const SANS_MEDIUM: &str = "IBM Plex Sans Medium";
const SANS_SEMI: &str = "IBM Plex Sans SemiBold";
const SERIF_MEDIUM: &str = "Newsreader Medium";
const MONO_MEDIUM: &str = "IBM Plex Mono Medium";

/// A font at a weight, by family name (see above); other families take the weight as asked.
fn weighted(family: impl AsRef<str>, weight: FontWeight) -> Font {
    let name = match (family.as_ref(), weight >= FontWeight::SEMIBOLD, weight >= FontWeight::MEDIUM) {
        (theme::PLEX_SANS, true, _) => SANS_SEMI,
        (theme::PLEX_SANS, false, true) => SANS_MEDIUM,
        (theme::NEWSREADER, _, true) => SERIF_MEDIUM,
        (theme::PLEX_MONO, _, true) => MONO_MEDIUM,
        (other, _, _) => return Font { weight, ..font(other.to_owned()) },
    };
    font(name.to_owned())
}

/// The palette of the paper you picked (light or dark).
fn p() -> &'static theme::Palette {
    theme::pal()
}

/// A palette color at an alpha.
fn tint(c: u32, a: u8) -> gpui::Rgba {
    rgba((c << 8) | a as u32)
}
const ERASER_R: f32 = 14.0;
/// Width of the text column.
/// The text column's full width (document px); narrower when the window can't hold it at the text size: see `col_w`.
const COL_W: f32 = 760.0;
const EDITOR_GUTTER: f32 = 52.0;
const EDITOR_FONT: f32 = 15.0;
const EDITOR_LH: f32 = 24.0;
const STATUS_H: f32 = 30.0;
const BLOCK_GAP: f32 = 26.0;
const COLUMN_TOP: f32 = 64.0;
const SKETCH_W: f32 = 760.0;
// The inline terminal: IBM Plex Mono advances 0.6 em per cell.
const TERM_FONT: f32 = 13.0;
const TERM_LH: f32 = 19.0;
const TERM_CELL: f32 = TERM_FONT * 0.6;
const TERM_PAD: f32 = 14.0;
const TERM_HEAD: f32 = 30.0;
/// The `block` of an anchor on a drawing on the page (its `item` is the drawing's key).
const INK_BLOCK: usize = usize::MAX;

/// A place the thread cursor can be: a line of a message of yours, a
/// top-level block of a reply (paragraph, heading, list, code, diagram), a
/// sketch, or a figure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Anchor {
    block: usize,
    part: usize,
    item: usize,
}

struct CommentDraft {
    at: Anchor,
    excerpt: String,
    editor: Editor,
}

struct Pending {
    block: usize,
    reply: Sender<Value>,
    from: String,
}

/// Agent ink being drawn in, a few samples per frame.
enum Target {
    Page,
    Sketch(usize, usize),
    Code,
}

/// The code editor's place in the window (window px) and its scale.
#[derive(Clone, Copy)]
struct CodeGeom {
    /// The scrolling body of the panel, below its header and above its status line.
    body: Rect,
    gutter: f32,
    /// Window px of code px (0, 0) at the current scroll.
    x0: f32,
    y0: f32,
    s: f32,
    /// The visible code area in code px.
    view_w: f32,
    view_h: f32,
}

impl CodeGeom {
    fn to_code(&self, x: f32, y: f32) -> (f32, f32) {
        ((x - self.x0) / self.s, (y - self.y0) / self.s)
    }
}

const SIDE_HEAD: f32 = 42.0;
/// One tool call's line in a reply.
const TOOL_ROW: f32 = 22.0;
/// Width of the notebook list on the left.
const NOTEBOOKS_W: f32 = 360.0;
const NOTEBOOKS_BUTTON: Rect = Rect::new(14.0, 12.0, 34.0, 34.0);
/// Space above the first line of code.
const CODE_TOP: f32 = 8.0;

/// A question about part of the code (ctrl+l): what it's about, and those lines, numbered.
struct CodeAsk {
    label: String,
    excerpt: String,
}

/// Row zero creates a notebook. The remaining rows index entries starting at one.
struct NotebookList {
    entries: Vec<notebook::Entry>,
    sel: usize,
    /// The row asking "delete this notebook?".
    confirm: Option<usize>,
}

/// "just now", "5 min ago", "3 h ago", "2 days ago", or the date.
fn ago(t: std::time::SystemTime) -> String {
    let secs = std::time::SystemTime::now().duration_since(t).map_or(0, |d| d.as_secs());
    match secs {
        0..60 => "just now".to_owned(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86_400 => format!("{} h ago", secs / 3600),
        86_400..604_800 => match secs / 86_400 {
            1 => "yesterday".to_owned(),
            d => format!("{d} days ago"),
        },
        _ => {
            // Days since the epoch to a civil date (Howard Hinnant's algorithm).
            let days = t.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() / 86_400) as i64 + 719_468;
            let era = days.div_euclid(146_097);
            let doe = days - era * 146_097;
            let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let d = doy - (153 * mp + 2) / 5 + 1;
            let m = if mp < 10 { mp + 3 } else { mp - 9 };
            let y = yoe + era * 400 + i64::from(m <= 2);
            const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
            format!("{} {d}, {y}", MONTHS[(m - 1) as usize])
        }
    }
}

/// Dictation through voxtype, driven by the send button.
#[derive(Clone, Copy, PartialEq)]
enum Voice {
    Idle,
    Recording(Instant),
    Transcribing,
}

/// How long a press on the send button is held before it starts recording.
const LONG_PRESS: Duration = Duration::from_millis(500);

/// A finger on the code: drags scroll it, a tap moves the cursor.
struct CodeTouch {
    start: (f32, f32),
    last: (f32, f32),
    moved: f32,
}

/// A finger on the book: where it came down and is now, how far it went, and how fast it is going (px/s).
struct BookTouch {
    start: (f32, f32),
    last: (f32, f32),
    at: Instant,
    moved: f32,
    speed: f32,
}

struct Anim {
    target: Target,
    stroke: Stroke,
    shown: usize,
}

struct FabPress {
    start: (f32, f32),
    fab: (f32, f32),
    moved: bool,
}

/// Where the send button was put.
#[derive(Clone, Copy, Debug, PartialEq)]
enum SendAt {
    Corner(usize),
    Free(f32, f32),
}

impl SendAt {
    fn from_setting(v: &Value) -> Option<SendAt> {
        if let Some(i) = v.get("corner").and_then(Value::as_u64).filter(|&i| i < 4) {
            return Some(SendAt::Corner(i as usize));
        }
        let a = v.as_array()?;
        Some(SendAt::Free(a.first()?.as_f64()? as f32, a.get(1)?.as_f64()? as f32))
    }

    fn setting(self) -> Value {
        match self {
            SendAt::Corner(i) => json!({"corner": i}),
            SendAt::Free(x, y) => json!([x, y]),
        }
    }
}

/// `/` in the notebook: the query, its matches (over the thread's anchors), the one shown, and where the
/// thread was when it opened (Esc goes back there).
struct Search {
    query: String,
    hits: Vec<crate::search::Hit>,
    sel: usize,
    origin: (Option<Anchor>, usize, Option<(Anchor, usize)>, bool, f32, Mode),
}

struct Gesture {
    start: Instant,
    start_pos: (f32, f32),
    last: (f32, f32),
    max_contacts: usize,
    moved: f32,
    fab: Option<(f32, f32)>,
    /// Started on the send button (its centre then): a drag moves it.
    send: Option<(f32, f32)>,
    /// A finger drawing (one contact that started on paper).
    inking: bool,
    contacts: usize,
    /// Started on a button: a tap, never ink.
    on_chrome: bool,
}

/// Measured during paint: where things ended up (document y = screen y + scroll).
#[derive(Default)]
struct Measured {
    /// Document rects of thread-cursor anchors.
    anchors: HashMap<Anchor, Rect>,
    /// (top, height) per block, then the composer.
    blocks: Vec<(f32, f32)>,
    /// Screen rects of buttons that live inside the document (figure Send/Skip).
    hits: Vec<(Rect, Action)>,
    /// Document rects of figure images, by block.
    figures: HashMap<usize, Rect>,
    /// Screen origin of the composer's text area.
    editor_origin: (f32, f32),
    /// Text layouts of the anchors the cursor moves through character by character.
    layouts: HashMap<Anchor, TextLayout>,
    /// Document (top, bottom) of the comment box being written.
    comment: Option<(f32, f32)>,
}

/// Strokes on the page drawn close together in time and space: one drawing,
/// selected, commented on and removed as a whole.
struct InkGroup {
    /// The origin id of its first stroke.
    key: u64,
    ids: Vec<u64>,
    rect: Rect,
    /// When its latest stroke was drawn (unix seconds), if known.
    t: Option<f64>,
    by_agent: bool,
}

/// The panel on the right of the notebook (`/side`, or the agent's `side_panel` tool).
struct Side {
    /// Keys go to the panel rather than the notebook.
    focused: bool,
    /// The `:` line being typed in the panel, and its tab completion.
    command: Option<String>,
    completion: Option<crate::complete::Cycle>,
    /// The slide: how far out it was (0 closed .. 1 open) when it last turned, and when.
    from: f32,
    since: Instant,
    open: bool,
}

const SIDE_SLIDE: f32 = 0.22;
/// The narrowest the panel can be dragged, and the least it leaves the notebook.
const SIDE_MIN: f32 = 280.0;
/// The notebook's least margin each side of its column, and the least it shrinks to: the panel's grip
/// stops where the notebook could no longer keep both.
const NB_MARGIN: f32 = 96.0;
const MIN_ZOOM: f32 = 0.45;
const NOTEBOOK_MIN: f32 = COL_W * MIN_ZOOM + 2.0 * NB_MARGIN;

/// The controls in the book's head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BookButton {
    Look,
    Trim,
    ZoomIn,
    ZoomOut,
    ZoomReset,
}

/// What the side panel can show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Face {
    Book,
    Code,
    Progress,
}

impl Side {
    /// How far out the panel is right now (0 closed .. 1 open), eased.
    fn shown(&self) -> f32 {
        let t = (self.since.elapsed().as_secs_f32() / SIDE_SLIDE).min(1.0);
        let eased = 1.0 - (1.0 - t).powi(3);
        let to = if self.open { 1.0 } else { 0.0 };
        self.from + (to - self.from) * eased
    }

    /// Where the slide ends: the notebook takes this width at once and the panel slides over it,
    /// so the notebook's text rewraps once instead of on every frame of the slide.
    fn settled(&self) -> f32 {
        if self.open { 1.0 } else { 0.0 }
    }

    fn turn(&mut self, open: bool) {
        if self.open != open {
            self.from = self.shown();
            self.since = Instant::now();
            self.open = open;
        }
    }
}

pub struct Channels {
    pub input: Receiver<InputEvent>,
    pub agent_events: Receiver<FromAgent>,
    pub agent: Sender<ToAgent>,
    pub ipc: Receiver<Request>,
}

pub struct Pad {
    nb: Notebook,
    history: History,
    editor: Editor,
    focus: FocusHandle,

    tool: Tool,
    color: usize,
    drawing: bool,
    erase_before: Option<Vec<Stroke>>,
    erase_changed: bool,
    last_erase: Option<(f32, f32)>,

    /// The notebook's part of the window (the side panel takes the rest).
    viewport: (f32, f32),
    window_w: f32,
    side: Option<Side>,
    /// A pen or finger that came down on the side panel: not ink until it lifts.
    side_pen: bool,
    side_touch: bool,
    /// The side panel is turned to the skill map rather than the code.
    progress: bool,
    /// The PDF read beside the notebook, and whether the panel shows it (rather than the code or skill map).
    book: Option<book::Reader>,
    book_front: bool,
    book_touch: Option<BookTouch>,
    /// How book pages look (light, dark, or as the notebook): one setting for every book.
    book_look: book::Look,
    /// The panel's width as dragged by its grip, a fraction of the window, for each face (book, code, skill map).
    side_fracs: [Option<f32>; 3],
    /// The grip is being dragged.
    side_resizing: bool,
    /// The notebook's scale on screen (it shrinks to fit a narrow window).
    zoom: f32,
    /// The human's text size (ctrl+= / ctrl+- / ctrl+0), a factor on `zoom`.
    text_scale: f32,
    /// The side panel's own text size (the code editor, the skill map): ctrl+= there changes only it.
    side_scale: f32,
    scale: f32,
    /// Where the window is on screen (for mapping the pen/touch digitizer).
    geometry: crate::geometry::Shared,
    window_active: bool,
    scroll: f32,
    scroll_target: Option<f32>,
    opening_notebook: bool,
    /// Fling velocity after a finger scroll (px/s), decaying.
    momentum: f32,
    motion: crate::motion::Motion,
    pad_last: Option<(Instant, SystemTime)>,
    last_tick: Instant,
    follow: bool,
    measured: Rc<RefCell<Measured>>,
    /// Visual rows of the editor: (line, first char, end char).
    rows: Vec<(usize, usize, usize)>,
    /// x of every char boundary, per editor line.
    line_xs: Vec<Vec<f32>>,

    tray_opened: Option<Instant>,
    /// Where the pencil button is, as the send button's place is kept. None: bottom left.
    fab: Option<SendAt>,
    fab_press: Option<FabPress>,
    /// Where the send button is: a corner spot (it stays in that corner as the notebook's width changes),
    /// or a place given as fractions of the notebook's area. None: its old place, beside the pencil.
    send_at: Option<SendAt>,
    /// The pen or mouse dragging the send button: where it came down, the button's centre then, and whether it has moved.
    send_drag: Option<((f32, f32), (f32, f32), bool)>,
    mouse: Option<(f32, f32)>,
    pen_hover: Option<(f32, f32)>,
    pen_in_range: bool,
    rubber: bool,
    pen_down: bool,
    pen_on_chrome: bool,
    gesture: Option<Gesture>,
    last_action: Option<(Action, Instant)>,
    g_pressed: Option<Instant>,

    agent: Sender<ToAgent>,
    model: Option<String>,
    agent_busy: bool,
    agent_down: Option<String>,
    msg_open: bool,
    anims: VecDeque<Anim>,
    /// Let Jev decide when a pause in handwriting deserves an answer.
    listen: bool,
    jev: Option<String>,
    jev_note: Option<String>,
    jev_pending: Option<String>,
    /// The timeline being rewritten from the conversation: its request, and how many turns it was given.
    timeline_pending: Option<(String, usize)>,
    /// After a text size change, for a few frames while the layout settles: the block that was mid-screen,
    /// how far into it (past 1: screen px below it), the screen y it was at, and frames left.
    keep_view: Option<(usize, f32, f32, u8)>,
    /// `/`: searching the conversation.
    search: Option<Search>,
    /// Page textures of a book put away, to hand back to the GPU on the next frame.
    book_retired: Vec<std::sync::Arc<gpui::RenderImage>>,
    /// The last search Enter kept, for n / N in the thread.
    last_search: Option<String>,
    pen_new_ink: bool,
    pen_lift_at: Option<Instant>,
    last_jev: Option<Instant>,
    last_ink_change: Option<Instant>,
    /// The thread cursor (normal mode in the conversation); None = in the composer.
    thread: Option<Anchor>,
    anchors: Vec<(Anchor, String)>,
    comment: Option<CommentDraft>,
    /// Byte offset of the cursor in the thread anchor's text.
    caret: usize,
    /// Where the selection started (v, V or a mouse drag); it ends at the cursor.
    sel_from: Option<(Anchor, usize)>,
    /// V: whole lines rather than characters.
    sel_lines: bool,
    /// A mouse drag is selecting text.
    mouse_select: bool,
    anchor_index: HashMap<Anchor, usize>,
    ink_groups: Vec<InkGroup>,
    /// Running shells, by terminal block id.
    terms: HashMap<u64, Terminal>,
    /// The terminal the keyboard types into.
    term_focus: Option<u64>,
    /// Scroll the comment box into view once it's laid out (it just opened, or grew).
    reveal_comment: bool,
    reveal_transcript: bool,
    /// The last object removed with backspace (index, block), for ctrl+z.
    removed: Option<(usize, Block)>,
    comment_rows: (Vec<(usize, usize, usize)>, Vec<Vec<f32>>),
    stroke_by_pen: bool,

    pending: Option<Pending>,
    /// An agent asking before a consequential action (canvas call id, what it wants to do).
    confirm: Option<(String, String)>,
    /// The ink as last sent to the agent (for exact erase ghosts).
    sent_ink: RefCell<Option<Vec<Stroke>>>,
    figures: HashMap<PathBuf, Figure>,
    last_export: Option<((f32, f32), f32)>,
    md_cache: RefCell<HashMap<u64, Rc<Vec<Md>>>>,
    save_at: Option<Instant>,
    show_messages: bool,
    toast: Option<(String, Instant)>,
    launched_by_cli: bool,
    /// The `:config` menu, while it is open.
    config: Option<ConfigMenu>,
    /// Every font family on the machine (filled the first time a picker opens).
    font_names: Rc<Vec<SharedString>>,
    /// The models the agent can switch to, as ("provider/id", display name).
    models: Vec<(SharedString, SharedString)>,

    /// The file in the side panel's code editor.
    code: Option<code::Doc>,
    /// Width of a character cell of the code font at `code::FONT` (measured when drawn).
    code_cell: f32,
    /// The pen is inking on the code (rather than the page).
    code_pen: bool,
    /// The last ink stroke went on the code (undo and Jev follow it).
    last_ink_code: bool,
    /// The column's width and zoom when it was last drawn: blocks off screen are left out only while they hold.
    culled_geom: (f32, f32),
    /// The last highlight made or rubbed out was on the book: undo goes there.
    last_ink_book: bool,
    /// The menu a right click opened on a highlight: its id, and where (window px).
    book_menu: Option<(u64, f32, f32)>,
    /// The note being written on a highlight: its id and the text so far.
    book_note: Option<(u64, String)>,
    /// A press that closed the menu or the note: the rest of it draws nothing.
    book_swallow: bool,
    code_touch: Option<CodeTouch>,
    code_hover: Option<(f32, f32)>,
    /// A mouse drag is selecting code.
    code_drag: Option<(usize, usize)>,
    code_checked: Instant,
    /// The next message asks about this part of the code.
    code_ask: Option<CodeAsk>,
    /// The list of notebooks on the left, while open.
    notebooks: Option<NotebookList>,
    /// The send button is held (since when), and whether holding it already started a recording.
    send_press: Option<Instant>,
    send_long: bool,
    voice: Voice,
    /// The dictation being recorded (or transcribed): speech interleaved with marks and comments.
    dictation: Option<dictation::Session>,
    /// Marks made while dictating, waiting to go out with the next message (their `[mark N]` tags are in it).
    dictated: Vec<dictation::Mark>,
    /// Fingers draw too (otherwise, as with a pencil on an iPad, only the pen draws and fingers scroll).
    finger_draw: bool,
    /// The hand on the glass is a resting palm (it came down near the pen, or looks like one): ignored until it lifts.
    touch_blocked: bool,
    /// When the pen last left the glass's range (a palm lifting just after is still the hand).
    pen_left_at: Option<Instant>,
    /// Runs of tool calls rolled open (block, first part), and when each last turned (open or shut).
    tools_open: HashSet<(usize, usize)>,
    tools_turned: HashMap<(usize, usize), Instant>,
}

/// The agent's model when none was picked (keep in step with agent/notebook-agent.ts).
const DEFAULT_MODEL: &str = "anthropic/claude-opus-5-5";

/// The rows of the `:config` menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigRow {
    Theme,
    Font(theme::Role),
    Size,
    Model,
    Fingers,
    Messages,
}

const CONFIG_ROWS: [ConfigRow; 8] = [
    ConfigRow::Theme,
    ConfigRow::Font(theme::Role::Headings),
    ConfigRow::Font(theme::Role::Text),
    ConfigRow::Font(theme::Role::Code),
    ConfigRow::Size,
    ConfigRow::Model,
    ConfigRow::Fingers,
    ConfigRow::Messages,
];

struct ConfigMenu {
    row: usize,
    picker: Option<Picker>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PickKind {
    Font(theme::Role),
    Model,
}

/// Choosing from a long list (a family for one role, or the agent's model): type to filter. Fonts preview on the
/// page as you move.
struct Picker {
    kind: PickKind,
    query: String,
    sel: usize,
    /// The family before the picker opened, put back on Esc.
    before: SharedString,
}

thread_local! {
    /// How much the notebook is scaled to fit the window (1 = full size).
    static ZOOM: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
    /// The text column's width this frame (document px): set with the zoom.
    static COL: std::cell::Cell<f32> = const { std::cell::Cell::new(COL_W) };
}

/// The text column's width (document px): COL_W, or less when larger text would run past the margins, so
/// the text wraps narrower instead.
fn col_w() -> f32 {
    COL.with(|c| c.get())
}

fn zoom() -> f32 {
    ZOOM.with(|z| z.get())
}

/// Document px -> screen px at the current zoom.
fn zp(v: f32) -> Pixels {
    px(v * zoom())
}

fn hash(text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

fn hsla(c: u32) -> Hsla {
    rgb(c).into()
}

impl Pad {
    pub fn new(
        channels: Channels,
        launched_by_cli: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let Channels {
            input,
            agent_events,
            agent,
            ipc,
        } = channels;
        markdown::warm_up();

        cx.spawn_in(window, async move |this, cx| {
            loop {
                Timer::after(Duration::from_millis(8)).await;
                let inputs: Vec<_> = input.try_iter().collect();
                let events: Vec<_> = agent_events.try_iter().collect();
                let requests: Vec<_> = ipc.try_iter().collect();
                let alive = this.update_in(cx, |this, window, cx| {
                    let mut dirty = false;
                    for e in inputs {
                        dirty |= this.on_input(e, cx);
                    }
                    for e in events {
                        this.on_agent(e);
                        dirty = true;
                    }
                    for r in requests {
                        this.on_request(r, window);
                        dirty = true;
                    }
                    dirty |= this.tick(cx);
                    if dirty {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();

        let focus = cx.focus_handle();
        focus.focus(window);
        let nb = Notebook::load(&notebook::path());
        let mut editor = Editor::new();
        editor.set_text(&nb.draft);
        editor.row = editor.lines.len() - 1;
        editor.col = editor.lines[editor.row].len();
        let settings = load_settings();
        theme::set_dark(settings.get("theme").and_then(Value::as_str) == Some("dark"));
        for role in theme::Role::ALL {
            if let Some(name) = settings.get(role.key()).and_then(Value::as_str) {
                theme::set_family(role, name.to_owned());
            }
        }
        let fab = SendAt::from_setting(&settings["fab_at"]).or_else(|| {
            // Kept in window px before: the corner it was nearest, on a screen of about this size.
            let v = settings.get("fab")?;
            let (x, y) = (v.get(0)?.as_f64()? as f32, v.get(1)?.as_f64()? as f32);
            Some(SendAt::Corner(match (x > 500.0, y > 400.0) {
                (false, false) => 0,
                (true, false) => 1,
                (false, true) => 2,
                (true, true) => 3,
            }))
        });
        let msg_open = false;

        let mut pad = Self {
            nb,
            history: History::default(),
            editor,
            focus,
            tool: Tool::Pen,
            color: 0,
            drawing: false,
            erase_before: None,
            erase_changed: false,
            last_erase: None,
            viewport: (1280.0, 800.0),
            window_w: 1280.0,
            side: None,
            side_pen: false,
            side_touch: false,
            progress: false,
            book: None,
            book_front: false,
            book_touch: None,
            book_look: load_settings()["book_look"].as_str().and_then(book::Look::parse).unwrap_or(book::Look::Auto),
            side_fracs: {
                let saved = load_settings();
                let f = |k: &str| saved["side_widths"][k].as_f64().map(|v| v as f32);
                [f("book"), f("code"), f("progress")]
            },
            side_resizing: false,
            zoom: 1.0,
            text_scale: settings.get("text_scale").and_then(Value::as_f64).map_or(1.0, |v| v as f32),
            side_scale: settings.get("side_text_scale").and_then(Value::as_f64).map_or(1.0, |v| v as f32),
            scale: 1.5,
            geometry: crate::geometry::spawn(),
            window_active: true,
            scroll: 0.0,
            scroll_target: None,
            opening_notebook: true,
            momentum: 0.0,
            motion: Default::default(),
            pad_last: None,
            last_tick: Instant::now(),
            follow: true,
            measured: Rc::new(RefCell::new(Measured::default())),
            rows: Vec::new(),
            line_xs: Vec::new(),
            tray_opened: None,
            fab,
            fab_press: None,
            send_at: SendAt::from_setting(&settings["send"]),
            send_drag: None,
            mouse: None,
            pen_hover: None,
            pen_in_range: false,
            rubber: false,
            pen_down: false,
            pen_on_chrome: false,
            gesture: None,
            last_action: None,
            g_pressed: None,
            agent,
            model: None,
            agent_busy: false,
            agent_down: None,
            msg_open,
            anims: VecDeque::new(),
            // Replies come when you ask (the send button); `:auto` lets Jev answer pauses in handwriting.
            listen: load_settings().get("auto_reply").and_then(Value::as_bool).unwrap_or(false),
            jev: None,
            jev_note: None,
            jev_pending: None,
            timeline_pending: None,
            keep_view: None,
            search: None,
            book_retired: Vec::new(),
            last_search: None,
            pen_new_ink: false,
            pen_lift_at: None,
            last_jev: None,
            last_ink_change: None,
            thread: None,
            anchors: Vec::new(),
            comment: None,
            caret: 0,
            sel_from: None,
            sel_lines: false,
            mouse_select: false,
            anchor_index: HashMap::new(),
            ink_groups: Vec::new(),
            terms: HashMap::new(),
            term_focus: None,
            removed: None,
            reveal_comment: false,
            reveal_transcript: false,
            comment_rows: (Vec::new(), Vec::new()),
            stroke_by_pen: false,
            pending: None,
            confirm: None,
            sent_ink: RefCell::new(None),
            figures: HashMap::new(),
            last_export: None,
            md_cache: RefCell::new(HashMap::new()),
            save_at: None,
            show_messages: settings.get("show_messages").and_then(Value::as_bool).unwrap_or(true),
            toast: None,
            launched_by_cli,
            config: None,
            font_names: Rc::new(Vec::new()),
            models: Vec::new(),
            code: None,
            code_cell: code::FONT * 0.6,
            code_pen: false,
            last_ink_code: false,
            last_ink_book: false,
            culled_geom: (0.0, 0.0),
            book_menu: None,
            book_note: None,
            book_swallow: false,
            code_touch: None,
            code_hover: None,
            code_drag: None,
            code_checked: Instant::now(),
            code_ask: None,
            notebooks: None,
            send_press: None,
            send_long: false,
            voice: Voice::Idle,
            dictation: None,
            dictated: Vec::new(),
            finger_draw: settings.get("finger_draw").and_then(Value::as_bool).unwrap_or(false),
            touch_blocked: false,
            pen_left_at: None,
            tools_open: HashSet::new(),
            tools_turned: HashMap::new(),
        };
        // The agent shows this notebook's conversation. A notebook from before each had its own uses the first one.
        if pad.nb.conversation.is_none() && !pad.nb.blocks.is_empty() {
            pad.nb.conversation = Some("root".to_owned());
        }
        let _ = pad.agent.send(ToAgent::Open { conversation: pad.nb.conversation.clone(), handoff: None });
        pad.restore_side();
        // A run cut off by a crash is resumed by the agent and streams again.
        if let Some(parts) = pad.nb.open_agent() {
            parts.retain(|p| !matches!(p, Part::Text(t) if t.trim().is_empty()));
        }
        pad
    }

    // ------------------------------------------------------------ helpers

    fn toggle_tray(&mut self) {
        self.tray_opened = self.tray_opened.is_none().then(Instant::now);
    }

    fn tray_progress(&self) -> f32 {
        self.tray_opened.map_or(0.0, |at| (at.elapsed().as_secs_f32() / 0.34).min(1.0))
    }

    /// The notebook's area the floating buttons move in (above the status line).
    fn float_area(&self) -> (f32, f32) {
        (self.viewport.0, self.viewport.1 - STATUS_H)
    }

    /// The send button's centre in the window.
    fn send_center(&self) -> (f32, f32) {
        let (w, h) = self.float_area();
        match self.send_at {
            Some(SendAt::Corner(i)) => ui::corner_spots(w, h)[i],
            Some(SendAt::Free(fx, fy)) => ui::clamp_fab((fx * w, fy * h), w, h),
            None => {
                // Level with the floating pencil button (where it rests by default if it was dragged up top).
                let fab = self.layout().fab;
                let cy = if fab.y + fab.h / 2.0 > self.viewport.1 / 2.0 { fab.y + fab.h / 2.0 } else { self.viewport.1 - STATUS_H - 52.0 };
                (w - 70.0 - ui::FAB / 2.0, cy)
            }
        }
    }

    /// Drag the send button: its centre from where it was by (dx, dy), pulled onto a corner when near one.
    /// A floating button dropped at `p` (window px): pulled onto a corner near one, else kept as fractions
    /// of the notebook's area, so it keeps its place as the side panel opens and shuts.
    fn place(&self, p: (f32, f32)) -> SendAt {
        let (w, h) = self.float_area();
        let (p, corner) = ui::gravity(p, w, h);
        match corner {
            Some(i) => SendAt::Corner(i),
            None => SendAt::Free(p.0 / w.max(1.0), p.1 / h.max(1.0)),
        }
    }

    /// Where a floating button kept as `at` is now (its centre).
    fn placed(&self, at: SendAt) -> (f32, f32) {
        let (w, h) = self.float_area();
        match at {
            SendAt::Corner(i) => ui::corner_spots(w, h)[i],
            SendAt::Free(fx, fy) => ui::clamp_fab((fx * w, fy * h), w, h),
        }
    }

    fn move_send(&mut self, origin: (f32, f32), dx: f32, dy: f32) {
        self.send_at = Some(self.place((origin.0 + dx, origin.1 + dy)));
        // a drag, not a press: no tap, no recording
        self.send_press = None;
        self.send_long = false;
    }

    fn layout(&self) -> Layout {
        let (w, h) = self.viewport;
        let fab = self.fab.map_or((52.0, h - STATUS_H - 52.0), |at| self.placed(at));
        Layout::new(w, h - STATUS_H, fab, self.tray_opened.is_some())
    }

    /// Left edge of the text column (document x is measured from the centre line).
    fn col_x(&self) -> f32 {
        -col_w() / 2.0
    }

    /// Height of the visible page, in document px.
    fn vh(&self) -> f32 {
        (self.viewport.1 - STATUS_H) / self.zoom
    }

    /// Window px -> document px (x from the centre line, y from the top).
    fn to_doc(&self, x: f32, y: f32) -> (f32, f32) {
        ((x - self.viewport.0 / 2.0) / self.zoom, y / self.zoom + self.scroll)
    }

    /// The document region on screen, in document px.
    fn view_rect(&self) -> Rect {
        let z = self.zoom;
        Rect::new(-self.viewport.0 / 2.0 / z, self.scroll, self.viewport.0 / z, self.viewport.1 / z)
    }

    // ------------------------------------------------------------- side panel

    /// The side panel as this notebook left it: its code, its book, and what was in front (or closed).
    fn restore_side(&mut self) {
        self.code = self.nb.code.clone().and_then(|saved| match code::Doc::restore(&saved) {
            Ok(doc) => Some(doc),
            Err(e) => {
                self.toast(e);
                None
            }
        });
        let have = self.book.as_ref().map(|b| b.path.to_string_lossy().into_owned());
        if have != self.nb.book {
            if let Some(old) = self.book.take() {
                self.book_retired.extend(old.close());
            }
            if let Some(path) = self.nb.book.clone() {
                match book::Reader::open(std::path::Path::new(&path)) {
                    Ok(r) => self.book = Some(r),
                    Err(e) => self.toast(format!("Could not open the book: {e}")),
                }
            }
        }
        let skills_open = self.nb.skills.as_ref().is_some_and(|m| m.open);
        self.progress = skills_open;
        let side = self.nb.side.clone().unwrap_or_else(|| {
            // Saved before notebooks kept their own panel.
            if skills_open {
                "progress"
            } else if self.nb.code.as_ref().is_some_and(|c| c.open) {
                "code"
            } else {
                "closed"
            }
            .to_owned()
        });
        let show = match side.as_str() {
            "book" if self.book.is_some() => Some((true, false)),
            "code" if self.code.is_some() => Some((false, false)),
            "progress" if self.nb.skills.is_some() => Some((false, true)),
            _ => None,
        };
        match show {
            Some((book, progress)) => {
                self.book_front = book;
                self.progress = progress;
                self.open_side(false);
            }
            None => {
                self.book_front = false;
                self.close_side();
            }
        }
    }

    fn open_side(&mut self, focus: bool) {
        if !self.side_open() {
            self.anchor_view();
        }
        let side = self.side.get_or_insert_with(|| Side { focused: false, command: None, completion: None, from: 0.0, since: Instant::now(), open: true });
        side.turn(true);
        side.focused |= focus;
    }

    fn close_side(&mut self) {
        if self.side_open() {
            self.anchor_view();
        }
        if let Some(side) = &mut self.side {
            side.turn(false);
            side.focused = false;
            side.command = None;
        }
    }

    fn side_open(&self) -> bool {
        self.side.as_ref().is_some_and(|s| s.open)
    }

    fn side_focused(&self) -> bool {
        self.side.as_ref().is_some_and(|s| s.open && s.focused)
    }

    fn focus_side(&mut self, on: bool) {
        if let Some(side) = self.side.as_mut().filter(|s| s.open) {
            side.focused = on;
            side.command = None;
        }
    }

    /// The panel shows the book: there is one, and it was put in front.
    fn book_shown(&self) -> bool {
        self.book.is_some() && self.book_front
    }

    /// The panel shows the skill map: there is one, and neither the book nor the code is in front of it.
    fn progress_shown(&self) -> bool {
        !self.book_shown() && self.nb.skills.is_some() && (self.progress || self.code.is_none())
    }

    fn code_shown(&self) -> bool {
        !self.book_shown() && self.code.is_some() && !self.progress_shown()
    }

    /// The face the panel shows.
    fn face(&self) -> Option<Face> {
        if self.book_shown() {
            Some(Face::Book)
        } else if self.progress_shown() {
            Some(Face::Progress)
        } else if self.code.is_some() {
            Some(Face::Code)
        } else {
            self.book.is_some().then_some(Face::Book)
        }
    }

    /// Turn the panel to the skill map (`:progress`).
    fn show_progress(&mut self, focus: bool) {
        if self.nb.skills.is_none() {
            return self.toast("No skill map yet (ask to be taught something)");
        }
        self.progress = true;
        self.book_front = false;
        self.open_side(focus);
    }

    /// The control in the panel's head that turns it to its next face, when it has more than one (the
    /// book, a file, the skill map): where it is, what it says, and the face it leads to.
    fn side_switch(&self) -> Option<(Rect, String, Face)> {
        let (_, close) = self.side_layout()?;
        let faces: Vec<Face> = [
            self.book.is_some().then_some(Face::Book),
            self.code.is_some().then_some(Face::Code),
            self.nb.skills.is_some().then_some(Face::Progress),
        ]
        .into_iter()
        .flatten()
        .collect();
        let now = self.face()?;
        let at = faces.iter().position(|f| *f == now)?;
        let next = *faces.get((at + 1) % faces.len()).filter(|f| **f != now)?;
        let label = match next {
            Face::Book => "book".to_owned(),
            Face::Code => self.code.as_ref()?.name(),
            Face::Progress => "progress".to_owned(),
        };
        let w = label.chars().count() as f32 * 6.4 + 18.0;
        Some((Rect::new(close.x - 6.0 - w, close.y + 2.0, w, 22.0), label, next))
    }

    fn turn_side(&mut self, face: Face) {
        self.book_front = face == Face::Book;
        self.progress = face == Face::Progress;
        self.code_reveal();
    }

    /// The panel's width when fully out.
    fn side_full_width(&self) -> f32 {
        if let Some(f) = self.face().and_then(|f| self.side_fracs[f as usize]) {
            return (self.window_w * f).clamp(SIDE_MIN, (self.window_w - NOTEBOOK_MIN).max(SIDE_MIN));
        }
        if self.code_shown() || self.book_shown() {
            // Code wants columns: about 90 of them at 100%.
            return (self.window_w * 0.5).clamp(420.0, 880.0).min(self.window_w * 0.62);
        }
        (self.window_w * 0.36).clamp(300.0, 520.0).min(self.window_w * 0.6)
    }

    /// The grip on the panel's left edge (window px), while it is out.
    fn side_grip(&self) -> Option<Rect> {
        let (card, _) = self.side_layout()?;
        self.side_open().then(|| Rect::new(card.x, card.y + 44.0, 12.0, (card.h - 88.0).max(20.0)))
    }

    /// Drag the panel's left edge to `x` (window px): its width for the face it shows.
    fn resize_side(&mut self, x: f32) {
        let Some(face) = self.face() else { return };
        let w = (self.window_w - x + 2.0).clamp(SIDE_MIN, (self.window_w - NOTEBOOK_MIN).max(SIDE_MIN));
        self.side_fracs[face as usize] = Some(w / self.window_w.max(1.0));
        if let Some(side) = self.side.as_mut() {
            side.from = 1.0;
        }
    }

    /// Let go of the grip: the widths are kept for next time.
    fn end_resize(&mut self) {
        if std::mem::take(&mut self.side_resizing) {
            let [b, c, p] = self.side_fracs;
            save_setting("side_widths", json!({"book": b, "code": c, "progress": p}));
            self.code_reveal();
        }
    }

    /// The window width the panel covers right now, mid-slide included.
    fn side_width(&self) -> f32 {
        self.side.as_ref().map_or(0.0, |s| self.side_full_width() * s.shown())
    }

    /// The window width the notebook gives the panel: all of it as soon as the panel turns.
    fn side_room(&self) -> f32 {
        self.side.as_ref().map_or(0.0, |s| self.side_full_width() * s.settled())
    }

    /// Window rects of the panel's card and its close button.
    fn side_layout(&self) -> Option<(Rect, Rect)> {
        self.side.as_ref()?;
        let full = self.side_full_width();
        let card = Rect::new(self.window_w - self.side_width() + 2.0, 10.0, full - 12.0, self.viewport.1 - 20.0);
        let close = Rect::new(card.x + card.w - 36.0, card.y + 8.0, 26.0, 26.0);
        Some((card, close))
    }

    fn in_side(&self, x: f32, y: f32) -> bool {
        self.side.is_some() && x >= self.viewport.0 && x <= self.window_w && y >= 0.0 && y <= self.viewport.1
    }

    /// The pen or a finger came down on the panel.
    fn side_tap(&mut self, x: f32, y: f32) {
        if let Some((_, _, face)) = self.side_switch().filter(|(r, ..)| r.contains(x, y)) {
            return self.turn_side(face);
        }
        if let Some((.., what)) = self.book_buttons().into_iter().find(|(r, ..)| r.contains(x, y)) {
            return self.book_button(what);
        }
        match self.side_layout() {
            Some((_, close)) if close.contains(x, y) => self.close_side(),
            _ => self.focus_side(true),
        }
    }

    fn side_key(&mut self, key: &vim::Key, cx: &mut Context<Self>) {
        // ctrl+= / ctrl+- / ctrl+0: the panel's own size (the book's zoom), never the notebook's.
        if key.ctrl && matches!(key.key.as_str(), "=" | "+" | "-" | "0") {
            if self.book_shown() {
                let cmd = match key.key.as_str() {
                    "-" => "zoom out",
                    "0" => "zoom",
                    _ => "zoom in",
                };
                self.book_command(cmd);
                let z = self.book.as_ref().map_or(1.0, |b| b.zoom());
                return self.toast(format!("Book zoom {:.0}%", z * 100.0));
            }
            self.set_side_scale(match key.key.as_str() {
                "-" => self.side_scale / 1.1,
                "0" => 1.0,
                _ => self.side_scale * 1.1,
            });
            self.code_reveal();
            return self.toast(format!("Side panel text {:.0}%", self.side_scale * 100.0));
        }
        if self.code_shown() {
            return self.code_key(key, cx);
        }
        if key.ctrl && key.key == "z" && self.book_shown() {
            return self.perform(if key.shift { Action::Redo } else { Action::Undo }, cx);
        }
        if self.side.as_ref().is_some_and(|s| s.command.is_none()) && key.ch.as_deref() != Some(":") && self.book_key(key) {
            return;
        }
        let Some(side) = self.side.as_mut() else { return };
        let Some(mut cmd) = side.command.take() else {
            if key.ch.as_deref() == Some(":") {
                side.command = Some(String::new());
            }
            return;
        };
        if key.key == "tab" {
            let dir = std::env::current_dir().unwrap_or_default();
            crate::complete::tab(&mut cmd, &mut side.completion, crate::complete::SIDE, &dir, key.shift);
            side.command = Some(cmd);
            return;
        }
        side.completion = None;
        match key.key.as_str() {
            "escape" => {}
            "backspace" => {
                if cmd.pop().is_some() {
                    side.command = Some(cmd);
                }
            }
            "enter" => match cmd.trim() {
                "" => {}
                "q" | "q!" | "close" => self.close_side(),
                "list" | "list notebooks" | "notebooks" | "ls" | "nb" | "buffers" => self.toggle_notebooks(),
                "qa" | "qa!" => {
                    self.save();
                    cx.quit();
                }
                "code" => self.open_code(None, true),
                "progress" => self.show_progress(true),
                "book" => {
                    self.book_command("");
                }
                c if c.starts_with("book ") => {
                    self.book_command(&c[5..]);
                }
                n if self.book_shown() && n.parse::<usize>().is_ok() => {
                    if let Some(b) = self.book.as_mut() {
                        b.goto(n.parse::<usize>().unwrap_or(1).saturating_sub(1));
                    }
                }
                other => self.toast(format!("Not a side panel command: :{other}  (try :q, :book <pdf>, :<page>)")),
            },
            _ => {
                if let Some(ch) = key.ch.as_ref().filter(|c| !key.ctrl && !c.chars().any(char::is_control)) {
                    cmd.push_str(ch);
                }
                side.command = Some(cmd);
            }
        }
    }

    /// `/name` typed in the composer: ours if we know it, otherwise a message like any other.
    fn slash_command(&mut self, cmd: &str) -> bool {
        match cmd {
            "side" => self.open_side(true),
            "progress" => self.show_progress(true),
            "code" => self.open_code(None, true),
            c if c.starts_with("code ") => self.open_code(Some(c[5..].trim()), true),
            "book" | "read" => {
                self.book_command("");
            }
            c if c.starts_with("book ") || c.starts_with("read ") => {
                self.book_command(&c[5..]);
            }
            _ => return false,
        }
        true
    }

    // ------------------------------------------------------------- book

    /// Where the book is in the window, while the side panel shows it.
    fn book_view(&self) -> Option<book::View> {
        if !self.book_shown() {
            return None;
        }
        let (card, _) = self.side_layout()?;
        let body = Rect::new(card.x, card.y + SIDE_HEAD, card.w, (card.h - SIDE_HEAD - STATUS_H).max(10.0));
        Some(book::View { body, sf: self.scale.max(1.0), zoom: self.book.as_ref().map_or(1.0, |b| b.zoom()) })
    }

    fn in_book(&self, x: f32, y: f32) -> bool {
        self.side_open() && self.book_view().is_some_and(|v| v.body.contains(x, y))
    }

    /// `:book …`: a PDF to open (or none: the one open, or the last one read), or how the pages look:
    /// dark | light | auto, trim | notrim, zoom <n> | zoom in | zoom out.
    fn book_command(&mut self, arg: &str) {
        let arg = arg.trim();
        let (word, rest) = arg.split_once(' ').map_or((arg, ""), |(a, b)| (a, b.trim()));
        if let Some(look) = book::Look::parse(word).filter(|_| rest.is_empty()) {
            return self.set_book_look(look);
        }
        let Some(b) = self.book.as_mut() else {
            if let Err(e) = self.open_book(Some(arg).filter(|a| !a.is_empty()), true) {
                self.toast(e);
            }
            return;
        };
        match (word, rest) {
            ("trim", "") | ("trim", "on") => b.set_trim(true),
            ("notrim", "") | ("trim", "off") => b.set_trim(false),
            ("zoom", "in") | ("+", "") => b.set_zoom(b.zoom() + 0.1),
            ("zoom", "out") | ("-", "") => b.set_zoom(b.zoom() - 0.1),
            ("zoom", z) if !z.is_empty() => match z.trim_end_matches('%').parse::<f32>() {
                Ok(v) => b.set_zoom(if v > 5.0 { v / 100.0 } else { v }),
                Err(_) => self.toast("zoom 1.3, zoom 130%, zoom in, zoom out"),
            },
            ("zoom", "") => b.set_zoom(1.0),
            _ => {
                if let Err(e) = self.open_book(Some(arg).filter(|a| !a.is_empty()), true) {
                    self.toast(e);
                }
                return;
            }
        }
        self.book_front = true;
        self.open_side(true);
    }

    /// Light, dark or as the notebook is: kept for every book.
    fn set_book_look(&mut self, look: book::Look) {
        self.book_look = look;
        save_setting("book_look", json!(look.as_str()));
        self.toast(match look {
            book::Look::Auto => "Book pages follow the notebook's theme",
            book::Look::Light => "Book pages as printed",
            book::Look::Dark => "Book pages by lamplight",
        });
    }

    /// The controls in the book's head (right to left, before the face switch): zoom out, the zoom,
    /// zoom in, trim, and the look. Where each is, what it says, what it does.
    fn book_buttons(&self) -> Vec<(Rect, String, BookButton)> {
        let (Some(b), Some((_, close))) = (self.book.as_ref().filter(|_| self.book_shown()), self.side_layout()) else { return Vec::new() };
        let mut right = self.side_switch().map_or(close.x, |(r, ..)| r.x) - 8.0;
        let items = [
            (self.book_look.as_str().to_owned(), BookButton::Look),
            ((if b.trim() { "trimmed" } else { "full page" }).to_owned(), BookButton::Trim),
            ("+".to_owned(), BookButton::ZoomIn),
            (format!("{:.0}%", b.zoom() * 100.0), BookButton::ZoomReset),
            ("−".to_owned(), BookButton::ZoomOut),
        ];
        let mut out = Vec::new();
        for (label, what) in items {
            let w = label.chars().count() as f32 * 6.4 + 14.0;
            let w = if label.chars().count() == 1 { 22.0 } else { w };
            right -= w;
            out.push((Rect::new(right, close.y + 2.0, w, 22.0), label, what));
            right -= 2.0;
        }
        out
    }

    fn book_button(&mut self, what: BookButton) {
        match what {
            BookButton::Look => self.set_book_look(self.book_look.next()),
            BookButton::Trim => {
                if let Some(b) = self.book.as_mut() {
                    let on = !b.trim();
                    b.set_trim(on);
                }
            }
            BookButton::ZoomIn => self.book_command("zoom in"),
            BookButton::ZoomOut => self.book_command("zoom out"),
            BookButton::ZoomReset => self.book_command("zoom"),
        }
    }

    /// Open a PDF in the side panel (None: the one open now, or the last one read).
    fn open_book(&mut self, path: Option<&str>, focus: bool) -> Result<(), String> {
        let path = match path.filter(|p| !p.trim().is_empty()) {
            Some(p) => {
                let p = code::expand_home(p.trim());
                if p.is_absolute() { p } else { std::env::current_dir().unwrap_or_default().join(p) }
            }
            None if self.book.is_some() => {
                self.book_front = true;
                self.open_side(focus);
                return Ok(());
            }
            None => match load_settings().get("book").and_then(Value::as_str) {
                Some(p) => PathBuf::from(p),
                None => return Err("Which book? :book <path to a pdf>".to_owned()),
            },
        };
        let same = self.book.as_ref().is_some_and(|b| path.canonicalize().is_ok_and(|p| p == b.path));
        if !same {
            let reader = book::Reader::open(&path)?;
            save_setting("book", json!(reader.path));
            // the old one's pages go back to the GPU on the next frame
            if let Some(old) = self.book.replace(reader) {
                self.book_retired.extend(old.close());
            }
        }
        self.book_front = true;
        self.progress = false;
        self.open_side(focus);
        Ok(())
    }

    /// The pen (or a mouse drag) on the book: highlights, or rubs them out.
    fn book_pen_event(&mut self, x: f32, y: f32, touching: bool, rubber: bool) {
        let Some(view) = self.book_view() else {
            if let Some(b) = self.book.as_mut() {
                b.cancel();
            }
            return;
        };
        let erase = rubber || self.tool == Tool::Eraser;
        if self.book_swallow {
            self.book_swallow = touching;
            return;
        }
        if touching && self.book.as_ref().is_some_and(|b| !b.inking()) && (self.book_menu.is_some() || self.book_note.is_some()) {
            // A press with the menu or a note open answers that, and draws nothing.
            self.book_swallow = true;
            if let Some((_, _, what)) = self.book_menu_items().into_iter().find(|(r, ..)| r.contains(x, y)) {
                return self.book_menu_pick(what);
            }
            if self.book_note_rect().is_some_and(|r| r.contains(x, y)) {
                return;
            }
            self.book_menu = None;
            self.save_book_note();
            return;
        }
        let Some(b) = self.book.as_mut() else { return };
        if touching && !b.inking() {
            b.stop();
            self.focus_side(true);
        }
        let Some(b) = self.book.as_mut() else { return };
        match b.pen(view, x, y, touching, erase) {
            Some(book::PenUp::Highlighted(text)) => {
                self.last_ink_book = true;
                self.last_ink_code = false;
                if text.is_empty() {
                    self.toast("No text under that: kept as a highlighted area");
                }
            }
            Some(book::PenUp::Erased(n)) => {
                self.last_ink_book = true;
                self.last_ink_code = false;
                self.toast(format!("Removed {n} highlight(s)"));
            }
            _ => {}
        }
    }

    /// A right click on the book: a menu for the highlight under it (edit its note, delete it).
    fn book_right_click(&mut self, x: f32, y: f32) {
        self.save_book_note();
        let (Some(view), Some(b)) = (self.book_view(), self.book.as_ref()) else { return };
        self.book_menu = b.highlight_at(view, x, y).map(|id| (id, x, y));
        if self.book_menu.is_some() {
            self.focus_side(true);
        }
    }

    /// The menu's rows (window px): Edit note, Delete.
    fn book_menu_items(&self) -> Vec<(Rect, &'static str, char)> {
        let (Some((id, x, y)), Some(view)) = (self.book_menu, self.book_view()) else { return Vec::new() };
        let has_note = self.book.as_ref().and_then(|b| b.highlight(id)).is_some_and(|h| h.note.is_some());
        let (w, h) = (148.0, 30.0);
        let body = view.body;
        let x = x.min(body.x + body.w - w - 6.0).max(body.x + 6.0);
        let y = y.min(body.y + body.h - 2.0 * h - 14.0).max(body.y + 6.0);
        vec![
            (Rect::new(x + 4.0, y + 4.0, w - 8.0, h), if has_note { "Edit note" } else { "Add note" }, 'e'),
            (Rect::new(x + 4.0, y + 4.0 + h, w - 8.0, h), "Delete", 'd'),
        ]
    }

    fn book_menu_pick(&mut self, what: char) {
        let Some((id, ..)) = self.book_menu.take() else { return };
        let Some(b) = self.book.as_mut() else { return };
        match what {
            'e' => {
                let text = b.highlight(id).and_then(|h| h.note.clone()).unwrap_or_default();
                self.book_note = Some((id, text));
            }
            'd' => {
                let gone = b.remove_highlights(&[id]);
                self.last_ink_book = true;
                self.last_ink_code = false;
                let what = gone.first().filter(|h| !h.text.is_empty()).map_or("the highlight".to_owned(), |h| {
                    let t: String = h.text.chars().take(40).collect();
                    format!("\"{t}{}\"", if h.text.chars().count() > 40 { "…" } else { "" })
                });
                self.toast(format!("Removed {what} (ctrl+z brings it back)"));
            }
            _ => {}
        }
    }

    /// Where the note being written goes (window px): under its highlight.
    fn book_note_rect(&self) -> Option<Rect> {
        let (id, text) = self.book_note.as_ref()?;
        let view = self.book_view()?;
        let r = self.book.as_ref()?.highlight_rect(view, *id)?;
        let body = view.body;
        let w = (body.w - 24.0).min(440.0);
        let x = r.x.min(body.x + body.w - w - 12.0).max(body.x + 12.0);
        let lines = text.split('\n').map(|l| 1 + l.chars().count() * 8 / w.max(80.0) as usize).sum::<usize>().max(1);
        Some(Rect::new(x, r.y + r.h + 6.0, w, 18.0 * lines as f32 + 40.0))
    }

    /// Keep the note being written (blank: no note).
    fn save_book_note(&mut self) {
        let Some((id, text)) = self.book_note.take() else { return };
        if let Some(b) = self.book.as_mut() {
            if b.set_note(id, Some(text.clone())) {
                self.last_ink_book = true;
                self.last_ink_code = false;
                self.toast(if text.trim().is_empty() { "Note removed" } else { "Note kept" });
            }
        }
    }

    /// Keys while the highlight menu or a note is open. False: not for them.
    fn book_overlay_key(&mut self, key: &vim::Key) -> bool {
        if self.book_menu.is_some() {
            match (key.key.as_str(), key.ch.as_deref()) {
                ("escape", _) => self.book_menu = None,
                (_, Some("e")) | ("enter", _) => self.book_menu_pick('e'),
                (_, Some("d")) | ("delete", _) | ("backspace", _) => self.book_menu_pick('d'),
                _ => {}
            }
            return true;
        }
        let Some((_, text)) = self.book_note.as_mut() else { return false };
        match key.key.as_str() {
            "escape" => self.book_note = None,
            "enter" if key.shift => text.push('\n'),
            "enter" => self.save_book_note(),
            "backspace" if key.ctrl => {
                let cut = text.trim_end().len();
                let start = text[..cut].rfind(char::is_whitespace).map_or(0, |i| i + 1);
                text.truncate(start);
            }
            "backspace" => {
                text.pop();
            }
            "u" if key.ctrl => text.clear(),
            _ if key.ctrl || key.alt => {}
            _ => {
                if let Some(c) = key.ch.as_deref().filter(|c| !c.is_empty() && !c.chars().any(char::is_control)) {
                    text.push_str(c);
                } else if key.key == "space" {
                    text.push(' ');
                }
            }
        }
        true
    }

    /// A finger on the book: drags scroll it (and fling it on); a tap gives the panel the keyboard.
    fn book_touch_event(&mut self, centroid: Option<(f32, f32)>) -> bool {
        let Some(view) = self.book_view() else {
            self.book_touch = None;
            return false;
        };
        match (centroid, self.book_touch.as_mut()) {
            (Some(c), None) => {
                if let Some(b) = self.book.as_mut() {
                    b.stop();
                }
                self.focus_side(true);
                self.book_touch = Some(BookTouch { start: c, last: c, at: Instant::now(), moved: 0.0, speed: 0.0 });
            }
            (Some(c), Some(t)) => {
                let (dx, dy) = (c.0 - t.last.0, c.1 - t.last.1);
                let dt = t.at.elapsed().as_secs_f32().max(0.001);
                t.moved = t.moved.max((c.0 - t.start.0).hypot(c.1 - t.start.1));
                t.speed = t.speed * 0.6 + (-dy / dt) * 0.4;
                t.last = c;
                t.at = Instant::now();
                if t.moved > 8.0 {
                    if let Some(b) = self.book.as_mut() {
                        b.scroll_by(view, -dy);
                        b.pan_by(view, -dx);
                    }
                }
            }
            (None, Some(_)) => {
                let t = self.book_touch.take().unwrap();
                if t.moved > 8.0 && t.at.elapsed() < Duration::from_millis(80) {
                    if let Some(b) = self.book.as_mut() {
                        b.fling(view, t.speed);
                    }
                }
            }
            (None, None) => {}
        }
        true
    }

    /// A key for the book (the panel has the keyboard and shows it). False: not a book key.
    fn book_key(&mut self, key: &vim::Key) -> bool {
        let Some(view) = self.book_view() else { return false };
        let Some(b) = self.book.as_mut() else { return false };
        let page = view.body.h - 2.0 * book::MARGIN;
        let ch = key.ch.as_deref().filter(|_| !key.ctrl);
        match (key.key.as_str(), ch, key.ctrl) {
            ("down", ..) | (_, Some("j"), _) => b.scroll_by(view, 60.0),
            ("up", ..) | (_, Some("k"), _) => b.scroll_by(view, -60.0),
            ("pagedown", ..) | ("space", _, false) | (_, Some(" "), _) | ("d", _, true) => b.scroll_by(view, page * 0.9),
            ("pageup", ..) | ("u", _, true) | (_, Some("b"), _) => b.scroll_by(view, -page * 0.9),
            (_, Some("n"), _) | ("right", ..) => {
                let p = b.page(view);
                b.goto(p + 1);
            }
            (_, Some("p"), _) | ("left", ..) => {
                let p = b.page(view);
                b.goto(p.saturating_sub(1));
            }
            (_, Some("+"), _) | (_, Some("="), _) => {
                let z = b.zoom();
                b.set_zoom(z + 0.1);
            }
            (_, Some("-"), _) => {
                let z = b.zoom();
                b.set_zoom(z - 0.1);
            }
            (_, Some("0"), _) => b.set_zoom(1.0),
            ("home", ..) => b.goto(0),
            ("end", ..) | (_, Some("G"), _) => {
                let n = b.pages();
                b.goto(n - 1);
            }
            _ => return false,
        }
        true
    }

    // ------------------------------------------------------------- code editor

    /// Where the code editor is in the window, while the side panel shows it.
    fn code_geom(&self) -> Option<CodeGeom> {
        if !self.code_shown() {
            return None;
        }
        let doc = self.code.as_ref()?;
        let (card, _) = self.side_layout()?;
        let s = self.side_scale;
        let body = Rect::new(card.x, card.y + SIDE_HEAD, card.w, (card.h - SIDE_HEAD - STATUS_H).max(10.0));
        let digits = doc.editor.lines.len().to_string().len().max(3) as f32;
        let gutter = (digits + 2.0) * self.code_cell * s * 0.86;
        Some(CodeGeom {
            body,
            gutter,
            x0: body.x + gutter - doc.scroll_x * s,
            y0: body.y + CODE_TOP - doc.scroll * s,
            s,
            view_w: (body.w - gutter) / s,
            view_h: (body.h - CODE_TOP) / s,
        })
    }

    fn in_code(&self, x: f32, y: f32) -> bool {
        self.side_open() && self.code_geom().is_some_and(|g| g.body.contains(x, y))
    }

    fn code_reveal(&mut self) {
        let (Some(g), cell) = (self.code_geom(), self.code_cell) else { return };
        if let Some(doc) = self.code.as_mut() {
            doc.reveal(g.view_h, g.view_w, cell);
        }
    }

    /// Open a file in the code editor (None: the one open last, or a scratch file).
    fn open_code(&mut self, path: Option<&str>, focus: bool) {
        self.progress = false;
        self.book_front = false;
        let path = match path.filter(|p| !p.is_empty()) {
            Some(p) => {
                let p = code::expand_home(p);
                if p.is_absolute() { p } else { self.code_dir().join(p) }
            }
            None if self.code.is_some() => {
                self.open_side(focus);
                return;
            }
            None => self.nb.code_files.last().map(|s| s.path.clone()).unwrap_or_else(|| self.code_dir().join("scratch.py")),
        };
        if let Err(e) = self.load_code(&path) {
            return self.toast(e);
        }
        self.open_side(focus);
    }

    /// Relative paths are taken from the open file's folder, or the agent's workspace.
    fn code_dir(&self) -> PathBuf {
        self.code
            .as_ref()
            .and_then(|d| d.path.parent().map(PathBuf::from))
            .unwrap_or_else(|| notebook::data_dir().join("workspace"))
    }

    /// Make `path` the file in the editor; the one it replaces is saved and remembered with its ink.
    fn load_code(&mut self, path: &std::path::Path) -> Result<(), String> {
        if self.code.as_ref().is_some_and(|d| d.path == path) {
            return Ok(());
        }
        let mut doc = match self.nb.code_files.iter().position(|s| s.path == path) {
            Some(i) => code::Doc::restore(&self.nb.code_files[i])?,
            None => code::Doc::open(path)?,
        };
        doc.told = 0;
        if let Some(mut old) = self.code.take() {
            if old.dirty() {
                if let Err(e) = old.save() {
                    self.toast(e);
                }
            }
            self.nb.code_files.retain(|s| s.path != old.path);
            self.nb.code_files.push(old.saved(false));
        }
        self.nb.code_files.retain(|s| s.path != doc.path);
        doc.editor.dir = doc.path.parent().map(PathBuf::from);
        self.code_pen = false;
        self.code = Some(doc);
        self.touch();
        Ok(())
    }

    /// A key for the code editor (the panel has the keyboard).
    fn code_key(&mut self, key: &vim::Key, cx: &mut Context<Self>) {
        // Ink undo and text size work here as on the page.
        if key.ctrl && key.key == "z" {
            return self.perform(if key.shift { Action::Redo } else { Action::Undo }, cx);
        }
        if key.ctrl && key.key == "l" {
            return self.ask_about_code();
        }
        let Some(doc) = self.code.as_mut() else { return };
        let outcome = doc.key(key);
        match outcome {
            vim::Outcome::None => {}
            // ctrl+enter: ask about it. The composer takes the keyboard; the code (and any selection) goes along.
            vim::Outcome::Send => {
                self.focus_side(false);
                self.thread = None;
                self.editor.mode = Mode::Insert;
                self.follow = true;
                self.scroll_target = Some(f32::MAX);
            }
            vim::Outcome::Quit => self.close_side(),
            vim::Outcome::Command(cmd) => self.code_command(&cmd, cx),
        }
        self.code_reveal();
        self.touch();
    }

    /// ctrl+l: ask about the selection, or else the lines just drawn on, or else the cursor's line.
    /// The composer takes the keyboard and the message goes out as a comment on those lines.
    fn ask_about_code(&mut self) {
        let Some(doc) = self.code.as_ref() else { return };
        let e = &doc.editor;
        let n = e.lines.len();
        let fresh = doc.ink_changes();
        let (r0, r1, what) = if let Some(((r0, c0), (r1, c1))) = e.selection() {
            let what = if e.mode == Mode::Visual && r0 == r1 { format!("line {}, columns {}-{}", r0 + 1, c0 + 1, c1 + 1) } else { String::new() };
            (r0, r1, what)
        } else if !fresh.added.is_empty() {
            let b = diff::bbox(fresh.added.iter().map(|&i| &doc.ink[i])).unwrap();
            let l0 = ((b.y / code::LH).floor().max(0.0) as usize).min(n - 1);
            let l1 = ((((b.y + b.h) / code::LH).ceil() as usize).max(l0 + 1) - 1).min(n - 1);
            (l0, l1, format!("the lines they marked, {}-{}", l0 + 1, l1 + 1))
        } else {
            (e.row, e.row, String::new())
        };
        let what = if !what.is_empty() {
            what
        } else if r0 == r1 {
            format!("line {}", r0 + 1)
        } else {
            format!("lines {}-{}", r0 + 1, r1 + 1)
        };
        self.code_ask = Some(CodeAsk { label: format!("{}, {what}", doc.name()), excerpt: doc.numbered(r0 + 1, r1 + 1) });
        self.focus_side(false);
        self.thread = None;
        self.comment = None;
        self.editor.mode = Mode::Insert;
        self.follow = true;
        self.scroll_target = Some(f32::MAX);
    }

    /// A `:` command in the code editor.
    fn code_command(&mut self, cmd: &str, cx: &mut Context<Self>) {
        let (name, arg) = cmd.split_once(' ').map_or((cmd, ""), |(a, b)| (a, b.trim()));
        if let Some(pattern) = cmd.strip_prefix("notfound ") {
            return self.toast(format!("Not found: {pattern}"));
        }
        if let Ok(line) = cmd.parse::<usize>() {
            if let Some(doc) = self.code.as_mut() {
                doc.editor.row = line.clamp(1, doc.editor.lines.len()) - 1;
                doc.editor.col = doc.editor.indent_of(doc.editor.row).len();
            }
            return;
        }
        let save = |this: &mut Self| -> bool {
            let Some(doc) = this.code.as_mut() else { return false };
            match doc.save() {
                Ok(()) => {
                    let name = doc.name();
                    this.toast(format!("Wrote {name}"));
                    true
                }
                Err(e) => {
                    this.toast(e);
                    false
                }
            }
        };
        match name {
            "w" | "write" => {
                if !arg.is_empty() {
                    let path = code::expand_home(arg);
                    let path = if path.is_absolute() { path } else { self.code_dir().join(path) };
                    if let Some(doc) = self.code.as_mut() {
                        doc.path = path;
                    }
                }
                save(self);
            }
            "wq" | "x" => {
                if save(self) {
                    self.close_side();
                }
            }
            "q" | "q!" | "close" => self.close_side(),
            "progress" => self.show_progress(true),
            "qa" | "qa!" => {
                save(self);
                self.save();
                cx.quit();
            }
            "e" | "edit" if !arg.is_empty() => self.open_code(Some(arg), true),
            "e!" | "e" | "edit" => {
                let Some(path) = self.code.as_ref().map(|d| d.path.clone()) else { return };
                let keep = self.code.as_ref().map(|d| d.saved(true));
                match code::Doc::open(&path) {
                    Ok(mut doc) => {
                        if let Some(k) = keep {
                            doc.ink = k.ink;
                            doc.notes = k.notes;
                            doc.scroll = k.scroll;
                            doc.editor.row = k.row.min(doc.editor.lines.len() - 1);
                        }
                        self.code = Some(doc);
                        self.toast("Reloaded from disk");
                    }
                    Err(e) => self.toast(e),
                }
            }
            "inkclear" | "clearink" => {
                if let Some(doc) = self.code.as_mut() {
                    doc.history.checkpoint(&doc.ink);
                    doc.ink.clear();
                    doc.notes.clear();
                }
                self.toast("Ink on the code cleared (ctrl+z brings it back)");
            }
            "set" => {
                let Some(doc) = self.code.as_mut() else { return };
                match arg.split_once('=') {
                    Some(("ts" | "sw" | "shiftwidth" | "tabstop", n)) => {
                        if let Ok(n) = n.parse::<usize>() {
                            doc.editor.indent_unit = " ".repeat(n.clamp(1, 8));
                        }
                    }
                    _ if arg == "noet" || arg == "noexpandtab" => doc.editor.indent_unit = "\t".into(),
                    _ => self.toast(format!("Not a setting here: {arg}")),
                }
            }
            "noh" | "nohlsearch" => {}
            "list" | "notebooks" | "ls" | "nb" | "buffers" => self.toggle_notebooks(),
            "new" | "enew" => self.switch_notebook(None),
            "book" => {
                self.book_command(arg);
            }
            other => self.toast(format!("Not a code command: :{other}  (tab completes; try :w :q :e <file> :<line> :book)")),
        }
    }

    /// The pen on the code: ink in code coordinates (a light tap moves the cursor instead).
    fn code_pen_event(&mut self, x: f32, y: f32, pressure: f32, touching: bool, rubber: bool) {
        let (Some(g), cell) = (self.code_geom(), self.code_cell) else { return };
        let (cx_, cy) = g.to_code(x, y);
        let tool = if rubber { Tool::Eraser } else { self.tool };
        let color = COLORS[self.color];
        if !self.code_pen && touching {
            self.focus_side(true);
        }
        let Some(doc) = self.code.as_mut() else { return };
        let mut marked = false;
        match (self.code_pen, touching) {
            (false, true) => {
                self.code_pen = true;
                if tool == Tool::Eraser {
                    doc.history.checkpoint(&doc.ink);
                    ink::erase(&mut doc.ink, cx_, cy, ERASER_R);
                } else {
                    doc.ink.push(Stroke::new(tool, color, Sample { x: cx_, y: cy, pressure }));
                }
            }
            (true, true) => {
                if tool == Tool::Eraser {
                    ink::erase(&mut doc.ink, cx_, cy, ERASER_R);
                    let xs: Vec<f32> = doc.notes.iter().map(|n| doc.note_x(n, cell)).collect();
                    let mut xs = xs.into_iter();
                    doc.notes.retain(|n| {
                        let x = xs.next().unwrap_or(n.x);
                        (x - cx_).abs() > 30.0 || (n.y + 10.0 - cy).abs() > 16.0
                    });
                } else if let Some(s) = doc.ink.last_mut() {
                    s.push(Sample { x: cx_, y: cy, pressure });
                }
            }
            (true, false) => {
                self.code_pen = false;
                // A tap, not a mark: put the cursor there.
                let tap = tool != Tool::Eraser
                    && doc.ink.last().is_some_and(|s| {
                        let (_, b) = s.shape();
                        !s.by_agent && b[2] - b[0] < 7.0 && b[3] - b[1] < 7.0
                    });
                if tap {
                    let s = doc.ink.pop().unwrap();
                    let p = s.samples[0];
                    let (row, col) = doc.hit(p.x, p.y, cell);
                    doc.editor.row = row;
                    doc.editor.col = col.min(doc.editor.lines[row].len().saturating_sub(usize::from(doc.editor.mode != Mode::Insert)));
                } else {
                    if tool != Tool::Eraser {
                        let mut before = doc.ink.clone();
                        before.pop();
                        doc.history.checkpoint(&before);
                    }
                    marked = true;
                    self.last_ink_code = true;
                    self.last_ink_book = false;
                    self.last_ink_change = Some(Instant::now());
                    self.pen_new_ink = true;
                    self.pen_lift_at = Some(Instant::now());
                }
                self.touch();
            }
            _ => {}
        }
        if marked {
            self.dictation_mark(true, false);
        }
    }

    /// Fingers on the code: drag scrolls, a tap moves the cursor. Returns whether it was ours.
    fn code_touch_event(&mut self, centroid: Option<(f32, f32)>) -> bool {
        let Some(t) = self.code_touch.as_mut() else { return false };
        let s = self.side_scale;
        match centroid {
            Some(c) => {
                let (dx, dy) = (c.0 - t.last.0, c.1 - t.last.1);
                t.moved = t.moved.max((c.0 - t.start.0).hypot(c.1 - t.start.1));
                t.last = c;
                if t.moved > 10.0 {
                    if let Some(doc) = self.code.as_mut() {
                        doc.scroll -= dy / s;
                        doc.scroll_x -= dx / s;
                    }
                    if let Some(g) = self.code_geom() {
                        if let Some(doc) = self.code.as_mut() {
                            doc.clamp_scroll(g.view_h);
                        }
                    }
                }
            }
            None => {
                let t = self.code_touch.take().unwrap();
                if t.moved <= 10.0 {
                    self.code_click(t.start.0, t.start.1);
                }
            }
        }
        true
    }

    /// Put the code cursor at a window point (and give the panel the keyboard).
    fn code_click(&mut self, x: f32, y: f32) -> Option<(usize, usize)> {
        let g = self.code_geom()?;
        let cell = self.code_cell;
        let (cx_, cy) = g.to_code(x, y);
        self.focus_side(true);
        let doc = self.code.as_mut()?;
        let (row, col) = doc.hit(cx_, cy, cell);
        if matches!(doc.editor.mode, Mode::Visual | Mode::VisualLine | Mode::Command) {
            doc.editor.mode = Mode::Normal;
        }
        doc.editor.row = row;
        doc.editor.col = if doc.editor.mode == Mode::Insert { col } else { col.min(doc.editor.lines[row].len().saturating_sub(1)) };
        Some((row, col))
    }

    /// Whether the pen and fingers are ours: the window is focused and on
    /// the workspace being shown. The evdev readers see every touch on the
    /// panel, whichever workspace is up.
    fn takes_input(&self) -> bool {
        let shown = self.geometry.lock().ok().and_then(|g| *g).is_none_or(|g| g.shown);
        self.window_active && shown
    }

    /// Digitizer position (normalized over the built-in display) -> window px.
    fn map_input(&self, nx: f32, ny: f32) -> (f32, f32) {
        match self.geometry.lock().ok().and_then(|g| *g) {
            Some(g) => g.map(nx, ny),
            None => (nx * self.viewport.0, ny * self.viewport.1),
        }
    }

    fn toast(&mut self, text: impl Into<String>) {
        if self.show_messages {
            self.toast = Some((text.into(), Instant::now()));
        }
    }

    fn set_show_messages(&mut self, on: bool) {
        self.show_messages = on;
        self.toast = None;
        save_setting("show_messages", json!(on));
    }

    fn touch(&mut self) {
        self.save_at = Some(Instant::now() + Duration::from_millis(800));
    }

    fn effective_tool(&self) -> Tool {
        if self.rubber { Tool::Eraser } else { self.tool }
    }

    fn composer_top(&self) -> Option<f32> {
        let m = self.measured.borrow();
        m.blocks.get(self.nb.blocks.len()).map(|b| b.0)
    }

    /// Bottom of the last block that's part of the conversation (not the composer).
    fn last_block_bottom(&self) -> f32 {
        let n = self.nb.blocks.len();
        if n == 0 {
            return COLUMN_TOP - BLOCK_GAP;
        }
        // Blocks added this frame aren't measured yet: use the last one that is.
        let m = self.measured.borrow();
        m.blocks
            .iter()
            .take(n)
            .filter(|(t, h)| *t != 0.0 || *h != 0.0)
            .map(|(t, h)| t + h)
            .fold(COLUMN_TOP - BLOCK_GAP, f32::max)
    }

    /// Handwriting below the conversation pushes the composer (and everything
    /// after it) down, so text never runs over ink. Returns the extra room.
    fn ink_room(&self) -> f32 {
        self.ink_room_after(self.last_block_bottom())
    }

    fn ink_room_after(&self, bottom: f32) -> f32 {
        let floor_from = bottom + 2.0;
        let mut floor = None::<f32>;
        let strokes = self
            .nb
            .ink
            .iter()
            .chain(self.anims.iter().filter(|a| matches!(a.target, Target::Page)).map(|a| &a.stroke));
        for s in strokes {
            let b = s.shape().1;
            if b[1] > floor_from {
                floor = Some(floor.map_or(b[3], |f: f32| f.max(b[3])));
            }
        }
        for n in &self.nb.notes {
            if n.y > floor_from {
                let bottom = n.y + n.size * 1.4;
                floor = Some(floor.map_or(bottom, |f: f32| f.max(bottom)));
            }
        }
        // Natural composer top = last bottom + gap; with a spacer there are two gaps.
        floor.map_or(0.0, |f| (f + 28.0 - bottom - 2.0 * BLOCK_GAP).max(0.0))
    }

    fn content_bottom(&self) -> f32 {
        let m = self.measured.borrow();
        let blocks = m.blocks.last().map_or(0.0, |(t, h)| t + h);
        let ink = self.nb.ink.iter().map(|s| s.shape().1[3]).fold(0.0f32, f32::max);
        blocks.max(ink + 40.0)
    }

    fn max_scroll(&self) -> f32 {
        // You can always scroll a little past the last thing: endless paper.
        (self.content_bottom() - self.vh() * 0.25).max(0.0)
    }

    /// Scroll directly (a finger dragging the page: 1:1, no easing).
    fn scroll_by(&mut self, dy: f32) {
        self.scroll = (self.scroll + dy).clamp(0.0, self.max_scroll().max(self.scroll));
        self.scroll_target = None;
        self.momentum = 0.0;
        if dy < 0.0 {
            self.follow = false;
        }
    }

    /// Scroll smoothly (wheel, keys): move the target, let the page glide there.
    fn glide_by(&mut self, dy: f32) {
        let base = self.scroll_target.filter(|t| *t != f32::MAX).unwrap_or(self.scroll);
        let max = self.max_scroll().max(self.scroll);
        self.scroll_target = Some((base + dy).clamp(0.0, max));
        self.momentum = 0.0;
        if dy < 0.0 {
            self.follow = false;
        }
    }

    fn hit(&self, x: f32, y: f32) -> Option<Action> {
        let layout = self.layout();
        if layout.is_chrome(x, y) {
            if layout.fab.contains(x, y) || layout.revealed_tray(self.tray_progress()).is_some_and(|r| r.contains(x, y)) {
                return layout.hit(x, y);
            }
            return None;
        }
        {
            let m = self.measured.borrow();
            // The smallest target under the point: a button inside a row wins over the row.
            m.hits.iter().filter(|(r, _)| r.contains(x, y)).min_by(|a, b| (a.0.w * a.0.h).total_cmp(&(b.0.w * b.0.h))).map(|(_, a)| *a)
        }.or_else(|| self.rail_hit(x, y))
    }

    fn is_chrome(&self, x: f32, y: f32) -> bool {
        self.layout().is_chrome(x, y) || self.hit(x, y).is_some()
    }

    // ------------------------------------------------------------- rail

    fn rail(&self) -> Vec<(f32, usize, Recap)> {
        let marks = self.nb.timeline();
        let n = marks.len();
        if n == 0 {
            return Vec::new();
        }
        let h = self.viewport.1;
        let gap = ((h - 220.0) / n as f32).clamp(3.0, 12.0);
        let y0 = h / 2.0 - gap * n as f32 / 2.0;
        marks
            .into_iter()
            .enumerate()
            .map(|(k, (b, recap))| (y0 + k as f32 * gap + gap / 2.0, b, recap))
            .collect()
    }

    fn rail_hit(&self, x: f32, y: f32) -> Option<Action> {
        if x < self.viewport.0 - 46.0 {
            return None;
        }
        let rail = self.rail();
        if rail.is_empty() {
            return None;
        }
        let gap = if rail.len() > 1 { rail[1].0 - rail[0].0 } else { 12.0 };
        rail.iter()
            .filter(|m| (m.0 - y).abs() <= (gap / 2.0).max(5.0))
            .min_by(|a, b| (a.0 - y).abs().total_cmp(&(b.0 - y).abs()))
            .map(|m| Action::Jump(m.1))
    }

    /// The block in view (for the rail's "current" mark).
    fn current_block(&self) -> Option<usize> {
        let m = self.measured.borrow();
        let mid = self.scroll + self.vh() * 0.4;
        m.blocks
            .iter()
            .take(self.nb.blocks.len())
            .enumerate()
            .filter(|(_, (top, _))| *top <= mid)
            .map(|(i, _)| i)
            .last()
    }

    // ------------------------------------------------------------- ink

    fn begin(&mut self, x: f32, y: f32, pressure: f32) {
        match self.effective_tool() {
            Tool::Eraser => {
                self.erase_before = Some(self.nb.ink.clone());
                self.erase_changed = false;
                self.last_erase = None;
                self.rub(x, y);
            }
            tool => {
                self.history.checkpoint(&self.nb.ink);
                let stroke = Stroke::new(tool, COLORS[self.color], Sample { x, y, pressure });
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
                self.nb.ink_times.insert(stroke.origin, now);
                self.nb.ink.push(stroke);
                self.drawing = true;
            }
        }
    }

    fn extend(&mut self, x: f32, y: f32, pressure: f32) {
        if self.drawing {
            if let Some(stroke) = self.nb.ink.last_mut() {
                stroke.push(Sample { x, y, pressure });
            }
        } else if self.erase_before.is_some() {
            self.rub(x, y);
        }
    }

    fn rub(&mut self, x: f32, y: f32) {
        let (lx, ly) = self.last_erase.unwrap_or((x, y));
        let steps = ((x - lx).hypot(y - ly) / 5.0).ceil().max(1.0) as usize;
        for i in 1..=steps {
            let t = i as f32 / steps as f32;
            let (px_, py_) = (lx + (x - lx) * t, ly + (y - ly) * t);
            if ink::erase(&mut self.nb.ink, px_, py_, ERASER_R) {
                self.erase_changed = true;
            }
            let before = self.nb.notes.len();
            self.nb
                .notes
                .retain(|n| (n.x - px_).abs() > 30.0 || (n.y + 10.0 - py_).abs() > 16.0);
            self.erase_changed |= before != self.nb.notes.len();
        }
        self.last_erase = Some((x, y));
    }

    fn end(&mut self) {
        let changed = self.drawing || self.erase_changed;
        let erased = !self.drawing && self.erase_changed;
        if let Some(before) = self.erase_before.take() {
            if self.erase_changed {
                self.history.checkpoint(&before);
            }
        }
        self.drawing = false;
        self.erase_changed = false;
        self.last_erase = None;
        if changed {
            self.last_ink_code = false;
            self.last_ink_book = false;
            self.last_ink_change = Some(Instant::now());
            self.dictation_mark(false, erased);
            if self.stroke_by_pen {
                self.pen_new_ink = true;
                self.pen_lift_at = Some(Instant::now());
            }
            self.touch();
        }
    }

    // ------------------------------------------------------------- actions

    fn press(&mut self, action: Action, at: (f32, f32), cx: &mut Context<Self>) {
        if let Some((last, when)) = self.last_action {
            if last == action && when.elapsed() < Duration::from_millis(220) {
                return;
            }
        }
        self.last_action = Some((action, Instant::now()));
        match action {
            Action::SendButton => {
                self.send_press = Some(Instant::now());
                self.send_long = false;
                self.send_drag = Some((at, self.send_center(), false));
            }
            Action::ToggleTray => {
                let fab = self.layout().fab;
                self.fab_press = Some(FabPress {
                    start: at,
                    fab: (fab.x + fab.w / 2.0, fab.y + fab.h / 2.0),
                    moved: false,
                });
            }
            other => self.perform(other, cx),
        }
    }

    fn drag(&mut self, at: (f32, f32)) -> bool {
        if let Some((start, origin, moved)) = self.send_drag {
            let (dx, dy) = (at.0 - start.0, at.1 - start.1);
            if moved || dx.hypot(dy) > 10.0 {
                self.send_drag = Some((start, origin, true));
                self.move_send(origin, dx, dy);
            }
            return true;
        }
        let Some(p) = self.fab_press.as_mut() else { return false };
        let (dx, dy) = (at.0 - p.start.0, at.1 - p.start.1);
        if dx.hypot(dy) > 6.0 {
            p.moved = true;
        }
        if p.moved {
            let to = (p.fab.0 + dx, p.fab.1 + dy);
            self.fab = Some(self.place(to));
        }
        true
    }

    fn release(&mut self) {
        if let Some((.., true)) = self.send_drag.take() {
            if let Some(at) = self.send_at {
                save_setting("send", at.setting());
            }
        }
        if let Some(p) = self.fab_press.take() {
            if p.moved {
                save_setting("fab_at", self.fab.map_or(Value::Null, SendAt::setting));
            } else {
                self.toggle_tray();
            }
        }
        if self.send_press.take().is_some() && !std::mem::take(&mut self.send_long) {
            self.send_tap();
        }
    }

    /// A tap on the send button: stop a recording (its words go in the composer), or send.
    fn send_tap(&mut self) {
        match self.voice {
            Voice::Recording(_) => self.stop_dictation(),
            Voice::Transcribing => self.toast("Still transcribing…"),
            Voice::Idle => self.send_message(),
        }
    }

    /// Long press on the send button: record until the next tap. Marks and comments made meanwhile
    /// are woven into the transcript where they happened.
    fn start_dictation(&mut self) {
        match dictation::Session::start() {
            Ok(session) => {
                self.dictation = Some(session);
                self.voice = Voice::Recording(Instant::now());
                self.toast("Listening… mark and comment as you talk");
            }
            Err(e) => self.toast(e),
        }
    }

    /// Stop recording; the last words are transcribed and the whole lot lands in the composer.
    fn stop_dictation(&mut self) {
        if let Some(session) = self.dictation.as_mut() {
            session.stop();
            self.voice = Voice::Transcribing;
        } else {
            self.voice = Voice::Idle;
        }
    }

    /// Something was drawn while dictating (the newest stroke, on the page or the code): it joins the
    /// transcript as a mark, described by what it is drawn over.
    fn dictation_mark(&mut self, on_code: bool, erased: bool) {
        if !matches!(self.voice, Voice::Recording(_)) || self.dictation.is_none() {
            return;
        }
        let (what, rect) = if on_code {
            let cell = self.code_cell;
            let Some(doc) = self.code.as_ref() else { return };
            let Some(stroke) = doc.ink.last() else { return };
            (format!("on the code ({}): {}", doc.name(), doc.describe(stroke, cell)), None)
        } else {
            let stroke = self.nb.ink.last().filter(|s| !s.by_agent && !erased);
            let Some(stroke) = stroke else {
                if let Some(d) = self.dictation.as_mut() {
                    d.mark("erased some ink".to_owned(), None);
                }
                return;
            };
            let (_, b) = stroke.shape();
            let r = Rect::new(b[0], b[1], (b[2] - b[0]).max(1.0), (b[3] - b[1]).max(1.0));
            // The passage it sits on: the text it overlaps most (with a little slack).
            let near = Rect::new(r.x - 24.0, r.y - 24.0, r.w + 48.0, r.h + 48.0);
            let over = |a: &Rect| ((near.x + near.w).min(a.x + a.w) - near.x.max(a.x)).max(0.0) * ((near.y + near.h).min(a.y + a.h) - near.y.max(a.y)).max(0.0);
            let best = self
                .measured
                .borrow()
                .anchors
                .iter()
                .filter(|(a, rect)| a.block != INK_BLOCK && over(rect) > 0.0)
                .max_by(|x, y| over(x.1).total_cmp(&over(y.1)))
                .map(|(a, _)| *a);
            let passage = best.map(|a| dictation::short(self.anchor_text(a), 70)).filter(|t| !t.is_empty());
            let at = format!("pen strokes at x={:.0}..{:.0}, y={:.0}..{:.0} (document px)", r.x, r.x + r.w, r.y, r.y + r.h);
            (match passage {
                Some(t) => format!("{at}, over \"{t}\""),
                None => format!("{at}, away from the text"),
            }, Some(r))
        };
        if let Some(d) = self.dictation.as_mut() {
            d.mark(what, rect);
        }
    }

    /// The words of a dictation, at the end of the composer, ready to send with the next tap.
    fn insert_dictation(&mut self, text: &str) {
        let text = text.trim();
        let mut draft = self.editor.text();
        if !draft.trim().is_empty() && !draft.ends_with([' ', '\n']) {
            draft.push(' ');
        }
        draft.push_str(text);
        self.editor.set_text(&draft);
        self.editor.row = self.editor.lines.len() - 1;
        self.editor.col = self.editor.lines[self.editor.row].len();
        self.editor.mode = Mode::Insert;
        self.nb.draft = draft;
        self.thread = None;
        self.focus_side(false);
        // Wait for the transcript to wrap before checking the new cursor position.
        self.reveal_transcript = true;
        self.touch();
    }

    fn toggle_auto_reply(&mut self) {
        self.listen = !self.listen;
        save_setting("auto_reply", json!(self.listen));
        self.toast(if self.listen {
            "Pauses in your handwriting will be read"
        } else {
            "Only replies when you send"
        });
    }

    /// The human's answer to the confirm card.
    fn decide(&mut self, allowed: bool) {
        if let Some((call_id, _)) = self.confirm.take() {
            let _ = self.agent.send(ToAgent::CanvasResult { call_id, result: json!({"ok": true, "allowed": allowed}) });
            self.toast(if allowed { "Allowed" } else { "Denied" });
        }
    }

    fn perform(&mut self, action: Action, cx: &mut Context<Self>) {
        self.end();
        match action {
            Action::Tool(tool) => self.tool = tool,
            Action::Color(i) => {
                self.color = i;
                if self.tool == Tool::Eraser {
                    self.tool = Tool::Pen;
                }
            }
            // Undo follows the ink: on the book's highlights while the book has the keyboard or was marked last.
            Action::Undo | Action::Redo if self.book_shown() && self.side_open() && (self.side_focused() || self.last_ink_book) => {
                let step = self.book.as_mut().and_then(|b| if action == Action::Undo { b.undo() } else { b.redo() });
                self.toast(match step {
                    Some(book::Step::Undid(w)) => format!("Undid {w}"),
                    Some(book::Step::Redid(w)) => format!("Redid {w}"),
                    None if action == Action::Undo => "Nothing to undo in the book".to_owned(),
                    None => "Nothing to redo in the book".to_owned(),
                });
            }
            // On the code while the code panel has the keyboard or was inked last.
            Action::Undo | Action::Redo if self.code_shown() && self.side_open() && (self.side_focused() || self.last_ink_code) => {
                if let Some(doc) = self.code.as_mut() {
                    if action == Action::Undo {
                        doc.history.undo(&mut doc.ink);
                    } else {
                        doc.history.redo(&mut doc.ink);
                    }
                }
                self.touch();
            }
            Action::Undo => {
                self.history.undo(&mut self.nb.ink);
                self.last_ink_code = false;
                self.last_ink_book = false;
                self.touch();
            }
            Action::Redo => {
                self.history.redo(&mut self.nb.ink);
                self.touch();
            }
            Action::Compose => {
                self.editor.mode = Mode::Insert;
                self.follow = true;
                self.scroll_target = Some(f32::MAX);
                self.tray_opened = None;
            }
            Action::ToggleTray => self.toggle_tray(),
            Action::Send => self.send_figure(cx),
            Action::Skip => self.finish_figure(json!({"status": "skipped"}), "Skipped", cx),
            Action::Allow => self.decide(true),
            Action::Deny => self.decide(false),
            Action::Notebooks => self.toggle_notebooks(),
            Action::SendButton => self.send_tap(),
            Action::ToggleTools(block, part) => {
                let key = (block, part);
                if !self.tools_open.remove(&key) {
                    self.tools_open.insert(key);
                }
                self.tools_turned.insert(key, Instant::now());
            }
            Action::OpenNotebook(row) => {
                // Tapping elsewhere while a row asks "delete?" just lets go of the question.
                if self.notebooks.as_mut().and_then(|l| l.confirm.take()).is_none() {
                    self.open_row(row);
                }
            }
            Action::DeleteNotebook(row) => self.ask_delete(row),
            Action::ConfirmDelete(yes) => self.confirm_delete(yes),
            Action::Jump(block) => {
                if let Some(&(top, _)) = self.measured.borrow().blocks.get(block) {
                    self.scroll_target = Some((top - 90.0).max(0.0));
                    self.follow = false;
                }
            }
        }
    }

    // ------------------------------------------------------------- talking

    fn screen_capture(&self) -> Option<Vec<u8>> {
        self.capture_region(0.0, self.viewport.0)
    }

    /// The side panel as the human sees it.
    fn capture_side(&self) -> Option<Vec<u8>> {
        self.capture_region(self.viewport.0, self.window_w - self.viewport.0)
    }

    /// A strip of the window (window px from `x0`, `width` wide, full height).
    fn capture_region(&self, x0: f32, width: f32) -> Option<Vec<u8>> {
        if !self.window_active || width < 2.0 {
            return None;
        }
        let geometry = self.geometry.lock().ok().and_then(|g| *g);
        let mut grim = std::process::Command::new("grim");
        match geometry {
            Some(g) => {
                let (x, y, w, h) = g.win;
                let w = w.min(x0 + width) - x0;
                grim.args(["-g", &format!("{},{} {}x{}", (x + x0).round(), y.round(), w.round(), h.round())]);
            }
            None if x0 > 0.0 => return None,
            None => {}
        }
        let out = grim.arg("-").output().ok()?;
        if !out.status.success() {
            return None;
        }
        let img = image::load_from_memory(&out.stdout).ok()?;
        let (w, h) = (width.round() as u32, self.viewport.1.round() as u32);
        let img = img.resize_exact(w, h, image::imageops::FilterType::Triangle);
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).ok()?;
        Some(png)
    }

    /// Ink the agent hasn't heard about yet: (strokes added, erased ghosts).
    fn ink_changes(&self) -> diff::Diff {
        let seen: HashSet<u64> = self.nb.seen_ink.iter().copied().collect();
        // Reconstruct the seen strokes: current ones it knows + nothing for erased
        // (we keep the last sent copy in memory for exact erase ghosts).
        let seen_strokes: Vec<Stroke> = self
            .sent_ink
            .borrow()
            .clone()
            .unwrap_or_else(|| self.nb.ink.iter().filter(|s| seen.contains(&s.id)).cloned().collect());
        diff::diff(&seen_strokes, &self.nb.ink)
    }

    fn send_message(&mut self) {
        let text = self.editor.text().trim_end().to_owned();
        if text.trim().strip_prefix('/').is_some_and(|cmd| self.slash_command(cmd)) {
            self.editor.clear();
            self.nb.draft.clear();
            return;
        }
        let quote = self.code_ask.as_ref().map(|a| (format!("{} (in the code editor)", a.label), a.excerpt.clone()));
        if self.send(text, quote) {
            // The question carries the lines: let go of the selection so the answer's marks show.
            if self.code_ask.take().is_some() {
                if let Some(doc) = self.code.as_mut().filter(|d| matches!(d.editor.mode, Mode::Visual | Mode::VisualLine)) {
                    doc.editor.mode = Mode::Normal;
                }
            }
            self.editor.clear();
            self.nb.draft.clear();
        }
    }

    /// What the agent hears about the code editor with a message: the file, where the human is in it,
    /// its text when it changed, and their ink on it (in lines and columns, and as a picture).
    /// Returns the context and how many ink changes on the code are news.
    fn code_context(&mut self, images: &mut Vec<Vec<u8>>) -> (String, usize) {
        if !self.side_open() || !self.code_shown() {
            return (String::new(), 0);
        }
        let cell = self.code_cell;
        let geom = self.code_geom();
        let Some(doc) = self.code.as_ref() else { return (String::new(), 0) };
        let changes = doc.ink_changes();
        let news = changes.added.len() + changes.erased.len();
        let e = &doc.editor;
        let n = e.lines.len();
        let (first, last) = geom.map_or((1, n), |g| ((doc.scroll / code::LH) as usize + 1, (((doc.scroll + g.view_h) / code::LH) as usize).min(n)));
        let mut out = format!(
            "\n\n<code_editor>\nThe human has {} open in the side panel code editor ({}, {n} lines{}). Its cursor is on line {}, column {}{}; they can see lines {first}-{last}.",
            doc.path.display(),
            doc.syntax,
            if doc.dirty() { ", unsaved changes" } else { "" },
            e.row + 1,
            e.col + 1,
            match e.mode {
                Mode::Insert => " (typing)",
                _ => "",
            },
        );
        if let Some(((r0, c0), (r1, c1))) = e.selection() {
            let picked = if e.mode == Mode::VisualLine || r1 > r0 {
                format!("lines {}-{}", r0 + 1, r1 + 1)
            } else {
                format!("line {}, columns {}-{}", r0 + 1, c0 + 1, c1 + 1)
            };
            out.push_str(&format!("\nThey have selected {picked}:\n```\n{}\n```", doc.numbered(r0 + 1, r1 + 1)));
        }
        if doc.told != doc.text_hash() {
            if n <= 600 {
                out.push_str(&format!("\nThe file as it is now (line numbers as in the gutter):\n```\n{}\n```", doc.numbered(1, n)));
            } else {
                let a = first.saturating_sub(40).max(1);
                out.push_str(&format!(
                    "\nThe file is long; lines {a}-{} as they are now (code_read shows the rest):\n```\n{}\n```",
                    (last + 40).min(n),
                    doc.numbered(a, last + 40)
                ));
            }
        } else {
            out.push_str("\nIts text has not changed since you last saw it.");
        }
        if !changes.added.is_empty() {
            let marks: Vec<String> = changes
                .added
                .iter()
                .enumerate()
                .map(|(i, &k)| format!("{}. {}", i + 1, doc.describe(&doc.ink[k], cell)))
                .collect();
            out.push_str(&format!("\nThey drew on the code with the pen ({} stroke(s)), over:\n{}", changes.added.len(), marks.join("\n")));
        }
        if !changes.erased.is_empty() {
            out.push_str("\nThey erased some ink on the code.");
        }
        let visible_ink = doc.ink.iter().any(|s| {
            let (_, b) = s.shape();
            b[3] > doc.scroll && b[1] < doc.scroll + geom.map_or(0.0, |g| g.view_h)
        });
        if news > 0 || visible_ink {
            if let Some(png) = self.capture_side() {
                images.push(png);
                out.push_str(&format!(
                    "\nImage {}: the code editor as the human sees it, with their ink (dark) and yours (terracotta).",
                    images.len()
                ));
            }
        }
        out.push_str("\nTo point at code, mark it with code_mark (lines and columns as numbered here); to change it, use code_edit.\n</code_editor>");
        if let Some(doc) = self.code.as_mut() {
            doc.told = doc.text_hash();
            doc.mark_seen();
        }
        (out, news)
    }

    /// What the agent hears about the book with a message: while it is on screen, or when the human
    /// read or highlighted something since the agent's last look.
    fn book_context(&mut self) -> String {
        let view = self.book_view().filter(|_| self.side_open());
        let where_ = match (self.side_open(), self.book_shown()) {
            (true, true) => "on screen",
            (true, false) => "behind another face of the panel right now",
            (false, _) => "the panel is closed right now",
        };
        let Some(b) = self.book.as_mut() else { return String::new() };
        let (fresh, read) = b.news();
        if view.is_none() && fresh == 0 && !read {
            return String::new();
        }
        b.context(view, where_)
    }

    /// Send a message (typed text, a comment on a passage, or just ink).
    /// `quote` is (what it is, the passage) for a comment on a passage.
    fn send(&mut self, text: String, quote: Option<(String, String)>) -> bool {
        let changes = self.ink_changes();
        let human_changes = changes.added.len() + changes.erased.len();
        let code_news = if self.side_open() && self.code_shown() { self.code.as_ref().map_or(0, |d| { let c = d.ink_changes(); c.added.len() + c.erased.len() }) } else { 0 };
        if text.trim().is_empty() && human_changes == 0 && code_news == 0 {
            self.toast("Write or draw something first");
            return false;
        }
        if self.agent_down.is_some() {
            self.toast("The agent is offline (see /tmp/sketchpad-agent.log)");
            return false;
        }
        let h = self.vh();
        let z = self.zoom;
        let half_w = self.viewport.0 / 2.0;
        let mut images = Vec::new();
        let mut context = format!(
            "\n\n<notebook>\nDocument coordinates: x in px from the notebook's centre line (the text column spans x={:.0}..{:.0}), y in px from the top of the notebook. The human is looking at y={:.0}..{:.0}. Your reply appears below this message at the bottom of the notebook.",
            -col_w() / 2.0,
            col_w() / 2.0,
            self.scroll,
            self.scroll + h
        );
        let visible_ink = self
            .nb
            .ink
            .iter()
            .any(|s| s.samples.iter().any(|p| p.y > self.scroll && p.y < self.scroll + h));
        if human_changes > 0 || visible_ink {
            if let Some(png) = self.screen_capture() {
                images.push(png);
                context.push_str(&format!(
                    "\nImage {}: the window as the human sees it (document x = (image x - {:.0}) / {:.2}, document y = image y / {:.2} + {:.0}).",
                    images.len(),
                    half_w,
                    z,
                    z,
                    self.scroll
                ));
            }
        }
        if human_changes > 0 {
            let added_box = diff::bbox(changes.added.iter().map(|&i| &self.nb.ink[i]));
            let erased_box = diff::bbox(&changes.erased);
            if let Some(changed) = diff::union(added_box, erased_box) {
                let region = Rect::new(changed.x - 50.0, (changed.y - 50.0).max(0.0), changed.w + 100.0, changed.h + 100.0);
                let added: HashSet<usize> = changes.added.iter().copied().collect();
                let mut layers: Vec<export::Layer> = changes
                    .erased
                    .iter()
                    .map(|g| export::Layer { stroke: g, color: 0xd33f3f, alpha: 0.35 })
                    .collect();
                for (i, s) in self.nb.ink.iter().enumerate() {
                    let alpha = if added.contains(&i) { s.alpha() } else { s.alpha() * 0.28 };
                    layers.push(export::Layer { stroke: s, color: s.color, alpha });
                }
                if let Ok(png) = export::render_layers(&layers, None, region, 1.0) {
                    images.push(png);
                    context.push_str(&format!(
                        "\nImage {}: just the ink that changed since your last look, document area [{:.0},{:.0}]-[{:.0},{:.0}] (document px = image px + ({:.0}, {:.0})): older ink faded, new ink dark, erased ink faint red. Text is not drawn in it; use the screen image for what the ink sits on.",
                        images.len(),
                        region.x,
                        region.y,
                        region.x + region.w,
                        region.y + region.h,
                        region.x,
                        region.y
                    ));
                }
            }
            let mut what = Vec::new();
            if !changes.added.is_empty() {
                what.push(format!("added {} stroke(s)", changes.added.len()));
            }
            if !changes.erased.is_empty() {
                what.push("erased some ink".to_owned());
            }
            context.push_str(&format!("\nThe human {} on the page since your last look.", what.join(" and ")));
        }
        context.push_str("\n</notebook>");
        let (code_context, code_news) = self.code_context(&mut images);
        context.push_str(&code_context);
        context.push_str(&self.book_context());
        // Marks made while dictating: what each [mark N] in the message is.
        let marks: Vec<String> = self.dictated.drain(..).filter(|m| body_has_tag(&text, m.n)).map(|m| format!("‹{}›: {}", m.n, m.what)).collect();
        if !marks.is_empty() {
            context.push_str(&format!(
                "\n\n<dictation>\nThe human spoke this message while annotating. Its ‹N› tags are where they drew while talking; ↳“passage” followed by words is a comment they typed on that passage at that point. The marks:\n{}\nThe ink itself is in the images above.\n</dictation>",
                marks.join("\n")
            ));
        }
        let human_changes = human_changes + code_news;
        let mut body = if text.trim().is_empty() {
            "(No typed message: look at what I drew or marked on the page or the code.)".to_owned()
        } else {
            text.clone()
        };
        if let Some((on, q)) = &quote {
            body = format!("<comment on=\"{on}\">\n<quote>\n{q}\n</quote>\n{body}\n</comment>");
        }
        let quote = quote.map(|(_, q)| q);

        // Captioned by a small model in a moment ("wrote \"draw something\"").
        let attachment = (human_changes > 0).then(|| String::new());
        let room = self.ink_room();
        if room > 0.0 {
            self.nb.blocks.push(Block::Space { height: room });
        }
        let request_id = format!(
            "m{}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
        );
        self.nb.blocks.push(Block::User {
            text: text.clone(),
            attachment,
            quote,
            request_id: Some(request_id.clone()),
            recap: None,
        });
        self.nb.blocks.push(Block::Agent {
            parts: Vec::new(),
            done: false,
            error: None,
        });
        self.msg_open = false;
        self.nb.seen_ink = self.nb.ink.iter().map(|s| s.id).collect();
        *self.sent_ink.borrow_mut() = Some(self.nb.ink.clone());
        self.pen_new_ink = false;
        self.follow = true;
        self.scroll_target = Some(f32::MAX);
        self.last_ink_change = None;
        self.touch();
        let describe = human_changes > 0 && !images.is_empty();
        let _ = self.agent.send(ToAgent::Send {
            request_id,
            text: body + &context,
            images,
            describe,
            typed: text,
        });
        true
    }

    fn ask_jev(&mut self) {
        // Writing on the code: Jev looks at the code panel.
        let on_code = self.last_ink_code && self.side_open() && self.code_shown();
        let image = on_code.then(|| self.capture_side()).flatten().or_else(|| self.screen_capture()).or_else(|| {
            let view = self.view_rect();
            let layers: Vec<export::Layer> = self
                .nb
                .ink
                .iter()
                .map(|s| export::Layer { stroke: s, color: s.color, alpha: s.alpha() })
                .collect();
            export::render_layers(&layers, None, view, self.zoom).ok()
        });
        let Some(image) = image.and_then(|png| fit_for_jev(&png)) else { return };
        eprintln!("jev: asking ({} bytes)", image.len());
        let recent = self
            .nb
            .blocks
            .iter()
            .rev()
            .find_map(|b| match b {
                Block::Agent { parts, .. } => Some(
                    parts
                        .iter()
                        .filter_map(|p| if let Part::Text(t) = p { Some(t.as_str()) } else { None })
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                _ => None,
            })
            .unwrap_or_default();
        let id = format!("j{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0));
        self.pen_new_ink = false;
        self.last_jev = Some(Instant::now());
        self.jev_pending = Some(id.clone());
        let _ = self.agent.send(ToAgent::ShouldRespond { request_id: id, image, text: recent });
    }

    /// Before a reply continues with a new part, leave room for any
    /// handwriting the human put below it meanwhile, so text never runs over ink.
    fn room_in_reply(&mut self) {
        match self.nb.open_agent() {
            None => return,
            Some(parts) if matches!(parts.last(), Some(Part::Space { .. })) => return,
            _ => {}
        }
        // Only when there is handwriting to make room for: otherwise each tool call would get a gap.
        let ink = self.ink_room();
        let room = ink + BLOCK_GAP - 10.0;
        if ink > 0.0 && room > 4.0 {
            if let Some(parts) = self.nb.open_agent() {
                parts.push(Part::Space { height: room });
            }
        }
    }

    fn agent_parts(&mut self) -> &mut Vec<Part> {
        if self.nb.open_agent().is_none() {
            self.nb.blocks.push(Block::Agent {
                parts: Vec::new(),
                done: false,
                error: None,
            });
            self.msg_open = false;
        }
        self.nb.open_agent().unwrap()
    }

    fn on_agent(&mut self, event: FromAgent) {
        match event {
            FromAgent::Ready { model, models } => {
                self.model = Some(model);
                self.models = models.into_iter().map(|(id, name)| (id.into(), name.into())).collect();
                self.agent_down = None;
                self.refresh_timeline();
            }
            FromAgent::Busy(busy) => {
                self.agent_busy = busy;
                if !busy {
                    if let Some(Block::Agent { done, parts, .. }) = self.nb.blocks.last_mut() {
                        parts.retain(|p| !matches!(p, Part::Text(t) if t.trim().is_empty()));
                        *done = true;
                    }
                    self.msg_open = false;
                    self.touch();
                    self.refresh_timeline();
                }
            }
            FromAgent::Timeline { request_id, entries } => {
                if let Some((_, turns)) = self.timeline_pending.take_if(|(id, _)| *id == request_id) {
                    match entries {
                        Ok(entries) if !entries.is_empty() => {
                            self.nb.set_timeline(entries, turns);
                            self.touch();
                        }
                        Ok(_) => eprintln!("timeline: no stops came back"),
                        Err(e) => eprintln!("timeline: {e}"),
                    }
                }
            }
            FromAgent::Jev { model, reason } => {
                self.jev = model;
                self.jev_note = (!reason.is_empty()).then_some(reason);
            }
            FromAgent::Verdict { request_id, probability, error } => {
                if self.jev_pending.as_deref() == Some(request_id.as_str()) {
                    self.jev_pending = None;
                    eprintln!("jev: verdict {probability:?} {error:?}");
                    match (probability, error) {
                        (Some(p), _) if p >= 0.6 && !self.pen_down && !self.agent_busy && matches!(self.voice, Voice::Idle) => {
                            self.send(String::new(), None);
                        }
                        (_, Some(e)) => self.toast(format!("Pause detection: {e}")),
                        _ => {}
                    }
                }
            }
            FromAgent::Described { request_id, text } => {
                for b in self.nb.blocks.iter_mut().rev() {
                    if let Block::User { request_id: Some(r), attachment, .. } = b {
                        if *r == request_id {
                            *attachment = Some(text);
                            break;
                        }
                    }
                }
                self.touch();
            }
            FromAgent::Partial(text) | FromAgent::Final(text) if text.is_empty() => {}
            FromAgent::Partial(text) => self.set_text(text, false),
            FromAgent::Final(text) => self.set_text(text, true),
            FromAgent::Tool { name, summary } => {
                self.room_in_reply();
                self.agent_parts().push(Part::Tool { name, summary });
                self.msg_open = false;
            }
            // The agent waits for the human's answer: the card replies when they decide.
            FromAgent::Canvas { call_id, op, payload } if op == "confirm" => {
                let what = payload.get("text").and_then(Value::as_str).unwrap_or("do something in your browser").to_owned();
                if let Some((old, _)) = self.confirm.replace((call_id, what)) {
                    let _ = self.agent.send(ToAgent::CanvasResult { call_id: old, result: json!({"ok": true, "allowed": false}) });
                }
            }
            FromAgent::Canvas { call_id, op, payload } => {
                let result = self.canvas_op(&op, &payload);
                let _ = self.agent.send(ToAgent::CanvasResult { call_id, result });
                self.touch();
            }
            FromAgent::Error(e) => {
                if let Some(Block::Agent { error, .. }) = self.nb.blocks.last_mut() {
                    *error = Some(e.clone());
                }
                self.toast(e);
            }
            FromAgent::Conversation(id) => {
                self.nb.conversation = Some(id);
                self.touch();
            }
            FromAgent::Exited(e) => {
                self.agent_busy = false;
                self.agent_down = Some(e.clone());
                self.toast(e);
            }
        }
    }

    /// Rewrite the margin timeline from the whole conversation when enough has been said since it was last
    /// written: after every turn while the conversation is short, every eighth or so of it once it is long.
    fn refresh_timeline(&mut self) {
        if self.timeline_pending.is_some() || self.agent_down.is_some() {
            return;
        }
        let n = self.nb.blocks.iter().filter(|b| matches!(b, Block::User { .. })).count();
        let covered = self.nb.timeline_turns;
        let step = if n <= 12 { 1 } else { n / 8 };
        if n < 2 || (covered <= n && n - covered < step) {
            return;
        }
        let id = format!("timeline-{}-{n}", self.nb.file.as_deref().unwrap_or("current"));
        let turns = self.nb.timeline_turns(120_000);
        let _ = self.agent.send(ToAgent::Timeline { request_id: id.clone(), turns, target: crate::timeline::stops_for(n) });
        self.timeline_pending = Some((id, n));
    }

    fn set_text(&mut self, text: String, finished: bool) {
        if !self.msg_open {
            self.room_in_reply();
        }
        let open = self.msg_open;
        let parts = self.agent_parts();
        match parts.last_mut() {
            Some(Part::Text(t)) if open => *t = text,
            _ => parts.push(Part::Text(text)),
        }
        self.msg_open = !finished;
        if finished {
            self.touch();
        }
    }

    fn canvas_op(&mut self, op: &str, payload: &Value) -> Value {
        match op {
            "side" => {
                if payload.get("open").and_then(Value::as_bool).unwrap_or(true) {
                    // The human may be typing: the panel opens beside them without taking the keyboard.
                    self.open_side(false);
                    json!({"ok": true, "summary": "The side panel is open."})
                } else {
                    self.close_side();
                    json!({"ok": true, "summary": "The side panel is closed."})
                }
            }
            "skills" => {
                let Some(list) = payload.get("skills").and_then(Value::as_array) else {
                    // No map given: the agent is asking what the saved one says.
                    let show = payload.get("show").and_then(Value::as_bool).unwrap_or(false);
                    let Some(map) = self.nb.skills.as_ref() else {
                        return json!({"ok": true, "summary": "There is no skill map yet."});
                    };
                    let skills: Vec<Value> = map
                        .skills
                        .iter()
                        .map(|s| json!({"name": s.name, "level": s.level, "note": s.note, "focus": s.focus}))
                        .collect();
                    let summary = format!("The skill map as saved: {}", json!({"topic": map.topic, "skills": skills}));
                    if show {
                        self.show_progress(false);
                    }
                    return json!({"ok": true, "summary": summary});
                };
                let skills: Vec<Skill> = list
                    .iter()
                    .filter_map(|s| {
                        Some(Skill {
                            name: s.get("name")?.as_str()?.trim().to_owned(),
                            level: s.get("level").and_then(Value::as_f64).unwrap_or(0.0).round().clamp(0.0, 5.0) as u8,
                            note: s.get("note").and_then(Value::as_str).unwrap_or("").trim().to_owned(),
                            focus: s.get("focus").and_then(Value::as_bool).unwrap_or(false),
                        })
                    })
                    .filter(|s| !s.name.is_empty())
                    .collect();
                if skills.is_empty() {
                    self.nb.skills = None;
                    self.progress = false;
                    return json!({"ok": true, "summary": "The skill map is cleared."});
                }
                let first = self.nb.skills.is_none();
                let topic = payload
                    .get("topic")
                    .and_then(Value::as_str)
                    .map(|t| t.trim().to_owned())
                    .filter(|t| !t.is_empty())
                    .or_else(|| self.nb.skills.as_ref().map(|m| m.topic.clone()))
                    .unwrap_or_default();
                self.nb.skills = Some(SkillMap { topic, skills, open: false });
                // A new map comes out beside the notebook (without taking the keyboard); after that it
                // changes where it is, and the panel is not taken from the code or reopened once closed.
                if first || payload.get("show").and_then(Value::as_bool).unwrap_or(false) {
                    self.show_progress(false);
                }
                let seen = if self.side_open() && self.progress_shown() {
                    "The human sees it in the side panel."
                } else {
                    "The side panel is not showing it right now (the human opens it with :progress)."
                };
                json!({"ok": true, "summary": format!("Skill map saved. {seen}")})
            }
            "checkpoint" if payload.get("requestId").is_some() => {
                let id = payload["requestId"].as_str().unwrap_or_default();
                let saved = serde_json::from_value::<Recap>(payload.clone())
                    .is_ok_and(|entry| self.nb.record_recap(id, entry));
                if saved { json!({"ok":true}) } else { json!({"ok":false,"error":"Invalid timeline entry or unknown turn"}) }
            }
            "checkpoint" => {
                let block = self.nb.blocks.len().saturating_sub(1);
                self.nb.checkpoints.push(Checkpoint {
                    block,
                    title: payload.get("title").and_then(Value::as_str).unwrap_or("Checkpoint").to_owned(),
                    summary: payload.get("summary").and_then(Value::as_str).unwrap_or("").to_owned(),
                    agent: true,
                });
                json!({"ok": true})
            }
            "draw" => {
                let ops: Ops = match payload.get("ops").cloned().map(serde_json::from_value) {
                    Some(Ok(ops)) => ops,
                    Some(Err(e)) => return json!({"ok": false, "error": format!("bad shapes: {e}")}),
                    None => Ops::default(),
                };
                let page = payload.get("anchor").and_then(Value::as_str) == Some("page");
                if page {
                    let (drawn, erased) = self.apply_page_ops(&ops, 1.0, (0.0, 0.0));
                    json!({"ok": true, "summary": format!("Drew {drawn} item(s) on the page, erased {erased} region(s).")})
                } else {
                    let built = ops::build(&ops, 1.0, (0.0, 0.0));
                    let bottom = built
                        .strokes
                        .iter()
                        .flat_map(|s| s.samples.iter().map(|p| p.y))
                        .chain(built.notes.iter().map(|n| n.y + n.size * 1.4))
                        .fold(40.0f32, f32::max);
                    let height = (bottom + 24.0).clamp(80.0, 1400.0);
                    let n = built.strokes.len() + built.notes.len();
                    self.room_in_reply();
                    let parts = self.agent_parts();
                    parts.push(Part::Sketch {
                        strokes: Vec::new(),
                        labels: built.notes,
                        height,
                    });
                    let pi = parts.len() - 1;
                    let bi = self.nb.blocks.len() - 1;
                    self.msg_open = false;
                    for stroke in built.strokes {
                        self.anims.push_back(Anim { target: Target::Sketch(bi, pi), stroke, shown: 1 });
                    }
                    json!({"ok": true, "summary": format!("Sketched {n} item(s) in your reply ({SKETCH_W:.0}x{height:.0}).")})
                }
            }
            "code_open" => {
                let Some(path) = payload.get("path").and_then(Value::as_str) else {
                    return json!({"ok": false, "error": "no path"});
                };
                let path = code::expand_home(path);
                if let Some(content) = payload.get("content").and_then(Value::as_str) {
                    // New content for the file: written to disk, then shown (an open copy takes it as an undoable change).
                    let mut body = content.to_owned();
                    if !body.ends_with('\n') {
                        body.push('\n');
                    }
                    if let Some(dir) = path.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    if let Err(e) = std::fs::write(&path, body) {
                        return json!({"ok": false, "error": format!("cannot write {}: {e}", path.display())});
                    }
                    if let Some(doc) = self.code.as_mut().filter(|d| d.path == path) {
                        doc.check_disk();
                    }
                }
                if let Err(e) = self.load_code(&path) {
                    return json!({"ok": false, "error": e});
                }
                self.progress = false;
                self.book_front = false;
                // The human may be typing: the panel opens beside them without taking the keyboard.
                self.open_side(false);
                let line = payload.get("line").and_then(Value::as_u64).map(|l| l as usize);
                let doc = self.code.as_mut().unwrap();
                if let Some(l) = line {
                    doc.editor.row = l.clamp(1, doc.editor.lines.len()) - 1;
                    doc.editor.col = doc.editor.indent_of(doc.editor.row).len();
                }
                let summary = format!(
                    "{} is open in the side panel ({} lines, {}). Its lines are numbered from 1 as in the gutter.",
                    doc.path.display(),
                    doc.editor.lines.len(),
                    doc.syntax
                );
                doc.told = doc.text_hash();
                self.code_reveal();
                json!({"ok": true, "summary": summary})
            }
            "code_read" => {
                let Some(doc) = self.code.as_mut() else { return json!({"ok": false, "error": "no file is open in the code editor"}) };
                let n = doc.editor.lines.len();
                let from = payload.get("start").and_then(Value::as_u64).map_or(1, |v| v as usize);
                let to = payload.get("end").and_then(Value::as_u64).map_or(n, |v| v as usize).min(from + 799);
                doc.told = doc.text_hash();
                json!({"ok": true, "summary": format!("{} ({} lines, {}{})\n{}", doc.path.display(), n, doc.syntax, if doc.dirty() { ", unsaved changes" } else { "" }, doc.numbered(from, to))})
            }
            "code_edit" => {
                let Some(doc) = self.code.as_mut() else { return json!({"ok": false, "error": "no file is open in the code editor"}) };
                let edits: Vec<(String, String)> = payload
                    .get("edits")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .map(|e| {
                                let s = |k: &str| e.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
                                (s("old"), s("new"))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                match doc.apply_edits(&edits) {
                    Ok(spans) => {
                        let saved = doc.save();
                        let first = spans.iter().map(|s| s.0).min().unwrap_or(0);
                        doc.editor.row = first.min(doc.editor.lines.len() - 1);
                        let shown: Vec<String> = spans
                            .iter()
                            .map(|&(a, b)| doc.numbered(a.saturating_sub(1).max(1), b + 2))
                            .collect();
                        doc.told = doc.text_hash();
                        self.code_reveal();
                        let note = saved.err().map(|e| format!(" (not saved: {e})")).unwrap_or_default();
                        json!({"ok": true, "summary": format!("Applied {} edit(s){note}; the file now has {} lines. Around the changes:\n{}", spans.len(), self.code.as_ref().unwrap().editor.lines.len(), shown.join("\n...\n"))})
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                }
            }
            "code_mark" => {
                let cell = self.code_cell;
                let view = self.code_geom().map(|g| g.view_h);
                let Some(doc) = self.code.as_mut() else { return json!({"ok": false, "error": "no file is open in the code editor"}) };
                if payload.get("clear").and_then(Value::as_bool).unwrap_or(false) {
                    doc.ink.retain(|s| !s.by_agent);
                    doc.notes.clear();
                    self.anims.retain(|a| !matches!(a.target, Target::Code));
                }
                let marks = payload.get("marks").and_then(Value::as_array).cloned().unwrap_or_default();
                if marks.is_empty() {
                    return json!({"ok": true, "summary": "Cleared your marks on the code."});
                }
                let (ops, first) = match doc.marks(&marks, cell) {
                    Ok(x) => x,
                    Err(e) => return json!({"ok": false, "error": e}),
                };
                // Bring the marks into view.
                if let Some(h) = view {
                    let y = (first - 1) as f32 * code::LH;
                    if y < doc.scroll || y > doc.scroll + h - 3.0 * code::LH {
                        doc.scroll = (y - 3.0 * code::LH).max(0.0);
                        doc.clamp_scroll(h);
                    }
                }
                let built = ops::build(&ops, 1.0, (0.0, 0.0));
                let n = built.strokes.len() + built.notes.len();
                doc.notes.extend(built.notes);
                for stroke in built.strokes {
                    self.anims.push_back(Anim { target: Target::Code, stroke, shown: 1 });
                }
                json!({"ok": true, "summary": format!("Marked {n} item(s) on the code.")})
            }
            "book_open" => {
                let path = payload.get("path").and_then(Value::as_str);
                if let Err(e) = self.open_book(path, false) {
                    return json!({"ok": false, "error": e});
                }
                let view = self.book_view();
                let b = self.book.as_mut().unwrap();
                if let Some(p) = payload.get("page").and_then(Value::as_u64).filter(|&p| p >= 1) {
                    b.goto(p as usize - 1);
                }
                let r = b.op("book_status", &json!({}), view);
                json!({"ok": true, "summary": format!("The book is open in the side panel. {}", r["summary"].as_str().unwrap_or(""))})
            }
            op if op.starts_with("book_") => {
                let mut said = None;
                if op == "book_view" {
                    if let Some(look) = payload.get("look").and_then(Value::as_str) {
                        match book::Look::parse(look) {
                            Some(l) => {
                                self.set_book_look(l);
                                said = Some(format!("look {}", l.as_str()));
                            }
                            None => return json!({"ok": false, "error": format!("look is one of dark | light | auto, not {look}")}),
                        }
                    }
                }
                if matches!(op, "book_undo" | "book_redo" | "book_highlight" | "book_unhighlight" | "book_note") {
                    self.last_ink_book = true;
                    self.last_ink_code = false;
                }
                let view = self.book_view().filter(|_| self.side_open());
                if let (Some(said), true) = (&said, payload.get("trim").is_none() && payload.get("zoom").is_none() && payload.get("scroll").is_none()) {
                    return json!({"ok": true, "summary": format!("Book: {said}.")});
                }
                match self.book.as_mut() {
                    Some(b) => {
                        let mut r = b.op(op, payload, view);
                        if let (Some(said), Some(sum)) = (said, r["summary"].as_str().map(str::to_owned)) {
                            r["summary"] = json!(format!("{sum} Also {said}."));
                        }
                        r
                    }
                    None => json!({"ok": false, "error": "no book is open (book_open opens one, or the human types :book <pdf>)"}),
                }
            }
            other => json!({"ok": false, "error": format!("unknown op {other}")}),
        }
    }

    /// Ops on the page itself (document coordinates after origin/scale).
    fn apply_page_ops(&mut self, ops: &Ops, scale: f32, origin: (f32, f32)) -> (usize, usize) {
        let built = ops::build(ops, scale, origin);
        self.flush_anims();
        self.history.checkpoint(&self.nb.ink);
        for r in &built.erase {
            ink::erase_rect(&mut self.nb.ink, r.x, r.y, r.w, r.h);
            self.nb.notes.retain(|n| !r.contains(n.x, n.y));
        }
        let drawn = built.strokes.len() + built.notes.len();
        self.nb.notes.extend(built.notes);
        for stroke in built.strokes {
            self.anims.push_back(Anim { target: Target::Page, stroke, shown: 1 });
        }
        // Agent ink is not news to the agent.
        (drawn, built.erase.len())
    }

    fn flush_anims(&mut self) {
        while let Some(a) = self.anims.pop_front() {
            self.land(a);
        }
    }

    fn land(&mut self, a: Anim) {
        match a.target {
            Target::Page => {
                self.nb.seen_ink.push(a.stroke.id);
                if let Some(s) = self.sent_ink.borrow_mut().as_mut() {
                    s.push(a.stroke.clone());
                }
                self.nb.ink.push(a.stroke);
            }
            Target::Sketch(b, p) => {
                if let Some(Block::Agent { parts, .. }) = self.nb.blocks.get_mut(b) {
                    if let Some(Part::Sketch { strokes, .. }) = parts.get_mut(p) {
                        strokes.push(a.stroke);
                    }
                }
            }
            Target::Code => {
                if let Some(doc) = self.code.as_mut() {
                    // Agent ink is not news to the agent.
                    doc.seen_ink.push(a.stroke.id);
                    if let Some(s) = doc.sent_ink.as_mut() {
                        s.push(a.stroke.clone());
                    }
                    doc.ink.push(a.stroke);
                }
            }
        }
    }

    fn animate(&mut self) -> bool {
        if self.pen_down || self.anims.is_empty() {
            return false;
        }
        let mut budget = 10;
        while budget > 0 {
            let Some(a) = self.anims.front_mut() else { break };
            let step = budget.min(a.stroke.samples.len() - a.shown);
            a.shown += step;
            budget -= step;
            if a.shown >= a.stroke.samples.len() {
                let a = self.anims.pop_front().unwrap();
                self.land(a);
            }
            if step == 0 && budget > 0 {
                budget -= 1;
            }
        }
        true
    }

    // ------------------------------------------------------------- figures (sketchpad ask)

    fn figure(&mut self, path: &PathBuf) -> Option<&Figure> {
        if !self.figures.contains_key(path) {
            let f = Figure::load(path).ok()?;
            self.figures.insert(path.clone(), f);
        }
        self.figures.get(path)
    }

    fn send_figure(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.pending.as_ref() else { return };
        let block = p.block;
        let Some(&(top, height)) = self.measured.borrow().blocks.get(block) else { return };
        let region = Rect::new(self.col_x() - 40.0, top - 10.0, col_w() + 80.0, height + 20.0);
        let k = self.scale.max(1.0);
        let image_rect = self.measured.borrow().figures.get(&block).copied();
        let image = match self.nb.blocks.get(block) {
            Some(Block::Figure { image: Some(path), .. }) => Some(path.clone()),
            _ => None,
        };
        let figure = image.and_then(|path| self.figure(&path).map(|_| path));
        let figure = figure.as_ref().and_then(|p| self.figures.get(p)).zip(image_rect);
        let layers: Vec<export::Layer> = self
            .nb
            .ink
            .iter()
            .map(|s| export::Layer { stroke: s, color: s.color, alpha: s.alpha() })
            .collect();
        match export::render_layers(&layers, figure, region, k).and_then(|png| export::save(&png, "drawing")) {
            Ok(path) => {
                self.last_export = Some(((region.x, region.y), k));
                let reply = json!({
                    "status": "sent",
                    "image": path,
                    "width": (region.w * k).round(),
                    "height": (region.h * k).round(),
                    "strokes": self.nb.ink.len(),
                });
                let from = self.pending.as_ref().map(|p| p.from.clone()).unwrap_or_default();
                self.finish_figure(reply, &format!("Sent to {from}"), cx);
            }
            Err(e) => self.toast(format!("Could not save drawing: {e}")),
        }
    }

    fn finish_figure(&mut self, reply: Value, message: &str, cx: &mut Context<Self>) {
        let Some(p) = self.pending.take() else { return };
        if let Some(Block::Figure { open, .. }) = self.nb.blocks.get_mut(p.block) {
            *open = false;
        }
        let _ = p.reply.send(reply);
        self.toast(message);
        self.touch();
        if self.launched_by_cli {
            cx.spawn(async |_, cx| {
                Timer::after(Duration::from_millis(700)).await;
                let _ = cx.update(|cx| cx.quit());
            })
            .detach();
        }
    }

    fn on_request(&mut self, request: Request, window: &mut Window) {
        match request.command {
            Command::Focus => {
                bring_to_front(window);
                let _ = request.reply.send(json!({"status": "ok"}));
            }
            Command::Snapshot => {
                let (w, h) = self.viewport;
                let k = self.zoom;
                let view = self.view_rect();
                let png = self.screen_capture().map(|p| (p, k)).or_else(|| {
                    let layers: Vec<export::Layer> = self
                        .nb
                        .ink
                        .iter()
                        .map(|s| export::Layer { stroke: s, color: s.color, alpha: s.alpha() })
                        .collect();
                    export::render_layers(&layers, None, view, k).ok().map(|p| (p, k))
                });
                let reply = match png.map(|(p, k)| (export::save(&p, "snapshot"), k)) {
                    Some((Ok(path), k)) => {
                        self.last_export = Some(((view.x, view.y), k));
                        json!({"status": "ok", "image": path, "width": w.round(), "height": h.round(), "strokes": self.nb.ink.len()})
                    }
                    Some((Err(e), _)) => json!({"status": "error", "error": e}),
                    None => json!({"status": "error", "error": "could not capture the page"}),
                };
                let _ = request.reply.send(reply);
            }
            Command::Draw { ops } => {
                let reply = match serde_json::from_value::<Ops>(ops) {
                    Ok(ops) => {
                        let view = self.view_rect();
                        let (origin, k) = self.last_export.unwrap_or(((view.x, view.y), self.zoom));
                        let (drawn, erased) = self.apply_page_ops(&ops, k, origin);
                        json!({"status": "ok", "drawn": drawn, "erased": erased})
                    }
                    Err(e) => json!({"status": "error", "error": format!("bad ops: {e}")}),
                };
                let _ = request.reply.send(reply);
            }
            Command::Ask {
                prompt,
                image,
                from,
                keep: _,
            } => {
                let (width, height) = match image.as_ref().and_then(|p| self.figure(p)) {
                    Some(f) => (f.width, f.height),
                    None if image.is_some() => {
                        let _ = request.reply.send(json!({"status": "error", "error": "cannot read the figure"}));
                        return;
                    }
                    None => (0, 0),
                };
                if let Some(old) = self.pending.take() {
                    if let Some(Block::Figure { open, .. }) = self.nb.blocks.get_mut(old.block) {
                        *open = false;
                    }
                    let _ = old.reply.send(json!({"status": "superseded"}));
                }
                let from = from.unwrap_or_else(|| "Your agent".into());
                self.nb.blocks.push(Block::Figure {
                    prompt,
                    from: from.clone(),
                    image,
                    width,
                    height,
                    open: true,
                });
                let block = self.nb.blocks.len() - 1;
                self.pending = Some(Pending { block, reply: request.reply, from });
                self.follow = true;
                self.scroll_target = Some(f32::MAX);
                self.touch();
                bring_to_front(window);
            }
        }
    }

    // ------------------------------------------------------------- input

    fn on_input(&mut self, event: InputEvent, cx: &mut Context<Self>) -> bool {
        let (w, h) = self.viewport;
        // The `:config` menu is up: the pen doesn't ink underneath it.
        if self.config.is_some() && matches!(event, InputEvent::Pen { .. }) {
            return false;
        }
        match event {
            InputEvent::PenConnected => false,
            InputEvent::Error(e) => {
                self.toast(e);
                true
            }
            InputEvent::Pen {
                x,
                y,
                pressure,
                touching,
                in_range,
                rubber,
            } => {
                if (self.pen_in_range || self.pen_down || self.code_pen) && !in_range && !touching {
                    self.pen_left_at = Some(Instant::now());
                }
                if !self.takes_input() {
                    self.pen_hover = None;
                    self.pen_in_range = false;
                    if self.pen_down {
                        self.pen_down = false;
                        self.end();
                    }
                    return true;
                }
                if touching {
                    self.momentum = 0.0;
                    self.pad_last = None;
                }
                let (x, y) = self.map_input(x, y);
                // The notebook list is open: the pen picks a row, or closes it; it doesn't ink.
                if self.notebooks.is_some() && touching && !self.pen_down && self.hit(x, y).is_none() {
                    if x > NOTEBOOKS_W + 10.0 {
                        self.notebooks = None;
                    }
                    self.pen_down = true;
                    self.pen_on_chrome = true;
                    return true;
                }
                // On the panel's grip: drag its edge.
                if self.side_resizing || (touching && !self.pen_down && self.side_grip().is_some_and(|g| g.contains(x, y))) {
                    self.pen_hover = None;
                    self.pen_in_range = in_range;
                    if touching {
                        self.side_resizing = true;
                        self.resize_side(x);
                    } else {
                        self.end_resize();
                    }
                    return true;
                }
                // On the book: the pen highlights (its other end, or the eraser tool, rubs highlights out).
                let book_inking = self.book.as_ref().is_some_and(|b| b.inking());
                if book_inking || (!self.pen_down && !self.side_pen && !self.code_pen && touching && self.in_book(x, y)) {
                    self.pen_hover = None;
                    self.pen_in_range = in_range;
                    self.rubber = rubber;
                    self.book_pen_event(x, y, touching, rubber);
                    return true;
                }
                // On the code: ink stays with the code it marks.
                if self.code_pen || (!self.pen_down && !self.side_pen && self.in_code(x, y)) {
                    self.pen_hover = None;
                    self.pen_in_range = in_range;
                    self.rubber = rubber;
                    self.code_hover = in_range.then_some((x, y));
                    if touching || self.code_pen {
                        self.stroke_by_pen = true;
                        self.code_pen_event(x, y, pressure, touching, rubber);
                    }
                    return true;
                }
                if self.code_hover.take().is_some() && !touching {
                    self.pen_in_range = in_range;
                }
                if self.side_pen || (touching && !self.pen_down && self.in_side(x, y)) {
                    if !self.side_pen {
                        self.side_tap(x, y);
                    }
                    self.side_pen = touching;
                    self.pen_hover = None;
                    self.pen_in_range = in_range;
                    return true;
                }
                let inside = x >= 0.0 && y >= 0.0 && x <= w && y <= h;
                if !inside && !self.pen_down {
                    // Hovering over another window.
                    self.pen_hover = None;
                    self.pen_in_range = false;
                    return true;
                }
                self.pen_in_range = in_range;
                self.rubber = rubber;
                self.pen_hover = in_range.then_some((x, y));
                let was_down = self.pen_down;
                self.pen_down = touching;
                let (doc_x, doc_y) = self.to_doc(x, y);
                match (was_down, touching) {
                    (false, true) => {
                        if let Some(action) = self.hit(x, y) {
                            self.pen_on_chrome = true;
                            self.press(action, (x, y), cx);
                        } else if self.is_chrome(x, y) {
                            self.pen_on_chrome = true;
                        } else {
                            self.pen_on_chrome = false;
                            self.stroke_by_pen = true;
                            self.begin(doc_x, doc_y, pressure);
                        }
                    }
                    (true, true) if self.pen_on_chrome => {
                        self.drag((x, y));
                    }
                    (true, true) => self.extend(doc_x, doc_y, pressure),
                    (true, false) => {
                        if self.pen_on_chrome {
                            self.pen_on_chrome = false;
                            self.release();
                        } else {
                            self.end();
                        }
                    }
                    _ => {}
                }
                true
            }
            InputEvent::Touch { at, contacts, palm } => self.on_touch(at, contacts, palm, cx),
        }
    }

    /// Touch: one finger draws on the paper (or taps a button, or drags the
    /// floating button); two fingers scroll. Ignored while the pen hovers,
    /// so a resting palm never draws.
    fn on_touch(&mut self, at: SystemTime, contacts: Vec<(f32, f32)>, palm: bool, cx: &mut Context<Self>) -> bool {
        if self.config.is_some() {
            self.gesture = None;
            return false;
        }
        // Palm rejection. A hand that touches while the pen is near (or just after it left), or that
        // the touchscreen calls a palm, is ignored until every finger is off the glass.
        if contacts.is_empty() && std::mem::take(&mut self.touch_blocked) {
            return false;
        }
        let pen_near = self.pen_in_range
            || self.pen_down
            || self.code_pen
            || self.book.as_ref().is_some_and(|b| b.inking())
            || self.pen_left_at.is_some_and(|t| t.elapsed() < Duration::from_millis(600));
        if !contacts.is_empty() && (self.touch_blocked || pen_near || palm || !self.takes_input()) {
            if !self.touch_blocked {
                self.touch_blocked = true;
                if let Some(g) = self.gesture.take() {
                    // A finger stroke the pen (or a palm) interrupted was the hand: take it back.
                    if g.inking {
                        self.drawing = false;
                        if self.erase_before.take().is_some() {
                            self.erase_changed = false;
                        } else {
                            self.history.undo(&mut self.nb.ink);
                        }
                    }
                    if self.send_press.is_some() && !self.pen_down {
                        self.send_press = None;
                        self.send_long = false;
                    }
                }
                self.code_touch = None;
                self.book_touch = None;
                self.side_touch = false;
                return true;
            }
            return false;
        }
        let (w, h) = self.viewport;
        let pts: Vec<(f32, f32)> = contacts.iter().map(|&(x, y)| self.map_input(x, y)).collect();
        let n = pts.len();
        let centroid = (n > 0).then(|| {
            (
                pts.iter().map(|p| p.0).sum::<f32>() / n as f32,
                pts.iter().map(|p| p.1).sum::<f32>() / n as f32,
            )
        });

        if self.gesture.is_none() {
            if self.side_resizing {
                match centroid {
                    Some(c) => self.resize_side(c.0),
                    None => self.end_resize(),
                }
                return true;
            }
            if let Some(c) = centroid.filter(|c| !self.side_touch && self.side_grip().is_some_and(|g| g.contains(c.0, c.1))) {
                self.side_resizing = true;
                self.resize_side(c.0);
                return true;
            }
            if self.side_touch {
                self.side_touch = n > 0;
                if self.book_touch.is_some() {
                    return self.book_touch_event(centroid);
                }
                return self.code_touch_event(centroid);
            }
            if let Some(c) = centroid.filter(|c| self.in_side(c.0, c.1)) {
                self.side_touch = true;
                if self.in_book(c.0, c.1) {
                    return self.book_touch_event(Some(c));
                } else if self.in_code(c.0, c.1) {
                    self.focus_side(true);
                    self.code_touch = Some(CodeTouch { start: c, last: c, moved: 0.0 });
                } else {
                    self.side_tap(c.0, c.1);
                }
                return true;
            }
        }
        let Some(g) = self.gesture.as_mut() else {
            if let Some(first) = centroid.filter(|c| c.0 >= 0.0 && c.1 >= 0.0 && c.0 <= w && c.1 <= h) {
                let fab = self.layout().fab;
                let on_fab = fab.contains(first.0, first.1);
                // The notebook list is open: a touch outside it closes it, and never inks.
                if self.notebooks.is_some() && self.hit(first.0, first.1).is_none() && first.0 > NOTEBOOKS_W + 10.0 {
                    self.notebooks = None;
                }
                let on_chrome = on_fab || self.is_chrome(first.0, first.1) || self.notebooks.is_some();
                let inking = n == 1 && !on_chrome && self.finger_draw;
                self.momentum = 0.0;
                self.pad_last = None;
                self.motion.start(at);
                self.gesture = Some(Gesture {
                    start: Instant::now(),
                    start_pos: first,
                    last: first,
                    max_contacts: n,
                    moved: 0.0,
                    fab: on_fab.then_some((fab.x + fab.w / 2.0, fab.y + fab.h / 2.0)),
                    send: (n == 1 && self.hit(first.0, first.1) == Some(Action::SendButton)).then(|| self.send_center()),
                    inking,
                    on_chrome,
                    contacts: n,
                });
                // A finger held on the send button: a long press records.
                if n == 1 && self.hit(first.0, first.1) == Some(Action::SendButton) {
                    self.send_press = Some(Instant::now());
                    self.send_long = false;
                }
                if inking {
                    self.stroke_by_pen = false;
                    let (dx, dy) = self.to_doc(first.0, first.1);
                    self.begin(dx, dy, 0.5);
                    return true;
                }
            }
            return false;
        };

        let Some(c) = centroid else {
            let g = self.gesture.take().unwrap();
            // Off the send button: it was a drag, not a tap.
            if self.send_press.is_some() && (g.moved >= 14.0 || g.max_contacts > 1) {
                self.send_press = None;
                self.send_long = false;
            }
            if g.inking {
                self.end();
                return true;
            }
            let speed = self.motion.touch_release(at);
            if (g.max_contacts >= 2 || !self.finger_draw) && speed != 0.0 {
                self.momentum = speed / self.zoom;
                return true;
            }
            if g.send.is_some() && g.moved > 10.0 {
                if let Some(at) = self.send_at {
                    save_setting("send", at.setting());
                }
                return true;
            }
            if g.fab.is_some() {
                if g.moved > 8.0 {
                    save_setting("fab_at", self.fab.map_or(Value::Null, SendAt::setting));
                } else {
                    self.toggle_tray();
                }
                return true;
            }
            if g.max_contacts == 1 && g.moved < 14.0 {
                if let Some(action) = self.hit(g.start_pos.0, g.start_pos.1) {
                    if action == Action::SendButton {
                        self.release();
                    } else if g.start.elapsed() < Duration::from_millis(700) {
                        self.press(action, g.start_pos, cx);
                        self.release();
                    }
                    return true;
                }
            }
            return false;
        };

        // A second finger turns a drawing into a scroll: take the stroke back.
        if n >= 2 && g.inking {
            g.inking = false;
            self.drawing = false;
            if self.erase_before.take().is_some() {
                self.erase_changed = false;
            } else {
                self.history.undo(&mut self.nb.ink);
            }
            let g = self.gesture.as_mut().unwrap();
            g.last = c;
            g.max_contacts = n;
            g.contacts = n;
            self.motion.start(at);
            return true;
        }
        let g = self.gesture.as_mut().unwrap();
        g.max_contacts = g.max_contacts.max(n);
        g.moved = g.moved.max((c.0 - g.start_pos.0).hypot(c.1 - g.start_pos.1));
        // Adding or lifting a finger shifts the centroid without moving the paper.
        if n != g.contacts && g.fab.is_none() && g.send.is_none() {
            if n > g.contacts {
                self.motion.start(at);
            }
            g.contacts = n;
            g.last = c;
            return true;
        }
        let dy = c.1 - g.last.1;
        g.last = c;
        if g.inking {
            let (x, y) = pts[0];
            let (dx, dy) = self.to_doc(x, y);
            self.extend(dx, dy, 0.5);
            return true;
        }
        if let Some(fab) = g.fab {
            if g.moved > 8.0 {
                let (sx, sy) = g.start_pos;
                self.fab = Some(self.place((fab.0 + c.0 - sx, fab.1 + c.1 - sy)));
            }
            return true;
        }
        if let Some(origin) = g.send.filter(|_| g.moved > 10.0) {
            let (sx, sy) = g.start_pos;
            self.move_send(origin, c.0 - sx, c.1 - sy);
            return true;
        }
        // Two fingers scroll; one does too when only the pen draws.
        if (n >= 2 || !self.finger_draw) && g.fab.is_none() && dy.abs() > 0.0 {
            self.motion.drag(at, -dy);
            self.scroll_by(-dy / self.zoom);
            return true;
        }
        false
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        let m = &ks.modifiers;
        let key = vim::Key {
            key: ks.key.clone(),
            ch: ks.key_char.clone(),
            ctrl: m.control,
            alt: m.alt,
            shift: m.shift,
        };
        let ch = ks.key_char.clone().filter(|c| !c.is_empty()).unwrap_or_else(|| ks.key.clone());
        if self.config.is_some() {
            self.config_key(&key, window);
            cx.notify();
            return;
        }
        if (self.book_menu.is_some() || self.book_note.is_some()) && !(self.side_open() && self.book_view().is_some()) {
            // The book went away under them.
            self.book_menu = None;
            self.save_book_note();
        }
        if (self.book_menu.is_some() || self.book_note.is_some()) && !(m.platform && !m.control) && self.book_overlay_key(&key) {
            cx.notify();
            return;
        }
        // The leader (the key beside the space, Super here; Alt works too), in any mode:
        // [ / ] the notebook / the side panel (] brings the panel out if it is away),
        // b the notebooks list on the left, / the side panel on the right.
        let leader = (m.platform || m.alt) && !m.control;
        if leader && matches!(ks.key.as_str(), "[" | "]" | "b" | "/") {
            match ks.key.as_str() {
                "[" => self.focus_side(false),
                "]" if self.side_open() => self.focus_side(true),
                "b" => self.toggle_notebooks(),
                "/" if self.side_open() => self.close_side(),
                _ if self.code.is_some() || self.book.is_some() || self.nb.skills.is_some() => self.open_side(true),
                _ => self.toast("Nothing in the side panel yet (:book, :code)"),
            }
            cx.notify();
            return;
        }
        // ctrl+o: the notebooks.
        if m.control && ks.key == "o" {
            self.toggle_notebooks();
            cx.notify();
            return;
        }
        if self.notebooks.is_some() {
            let key = vim::Key { key: if ks.key_char.as_deref() == Some("G") { "G".into() } else { ks.key.clone() }, ..key };
            self.notebooks_key(&key);
            cx.notify();
            return;
        }
        // ctrl+w steps between the notebook and the side panel (in insert mode it still deletes a word).
        let typing = self.editor.mode == Mode::Insert || self.term_focus.is_some() || self.comment.is_some();
        if m.control && ks.key == "w" && self.side_open() && (self.side_focused() || !typing) {
            let on = !self.side_focused();
            self.focus_side(on);
            cx.notify();
            return;
        }
        if self.side_focused() {
            self.side_key(&key, cx);
            cx.notify();
            return;
        }
        if self.search.is_some() {
            self.search_key(&key);
            cx.notify();
            return;
        }
        if m.control && ks.key == "`" {
            self.toggle_terminal();
            cx.notify();
            return;
        }
        // The confirm card: y allows, n or Esc denies (not while typing in a terminal or a comment).
        if self.confirm.is_some() && self.term_focus.is_none() && self.comment.is_none() && self.editor.mode != Mode::Insert {
            match ks.key.as_str() {
                "y" => {
                    self.decide(true);
                    cx.notify();
                    return;
                }
                "n" | "escape" => {
                    self.decide(false);
                    cx.notify();
                    return;
                }
                _ => {}
            }
        }
        // Typing in a terminal: every key is the shell's, except Esc, which leaves it.
        if let Some(id) = self.term_focus {
            if ks.key == "escape" {
                self.leave_terminal();
            } else if let Some(t) = self.terms.get(&id) {
                if m.control && m.shift && ks.key == "v" {
                    if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                        t.write(terminal::paste_bytes(&text, t.bracketed_paste()));
                    }
                } else if let Some(bytes) = terminal::key_bytes(&ks.key, ks.key_char.as_deref(), m.control, m.alt, t.app_cursor()) {
                    t.write(bytes);
                }
            }
            cx.notify();
            return;
        }
        // Omarchy sends Ctrl+V for both universal paste and Hex dictation.
        if m.control && !m.alt && ks.key == "v" {
            if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()).filter(|s| !s.is_empty()) {
                if let Some(comment) = self.comment.as_mut() {
                    comment.editor.paste(&text);
                    self.reveal_comment = true;
                } else if self.editor.mode != Mode::Command {
                    self.thread = None;
                    self.sel_from = None;
                    self.follow = true;
                    self.editor.paste(&text);
                    self.nb.draft = self.editor.text();
                    self.touch();
                    self.reveal_cursor();
                }
                cx.notify();
            }
            return;
        }
        if m.control && !m.shift && ks.key == "z" {
            if let Some((at, block)) = self.removed.take() {
                let at = at.min(self.nb.blocks.len());
                self.insert_block(at, block);
                // The cursor goes back onto its last line.
                self.anchors = self.compute_anchors();
                self.anchor_index = self.anchors.iter().enumerate().map(|(i, (a, _))| (*a, i)).collect();
                let last = self.anchors.iter().rev().find(|(a, _)| a.block == at).map(|(a, _)| *a);
                self.editor.mode = Mode::Normal;
                self.set_thread(last);
                self.toast("Terminal back");
                self.touch();
                cx.notify();
                return;
            }
        }
        // Ink undo lives outside vim.
        if m.control && ks.key == "z" {
            self.perform(if m.shift { Action::Redo } else { Action::Undo }, cx);
            cx.notify();
            return;
        }
        // ctrl+= / ctrl+- / ctrl+0: text size. The whole page scales, so ink stays on its words.
        if m.control && matches!(ks.key.as_str(), "=" | "+" | "-" | "0") {
            self.set_text_scale(match ks.key.as_str() {
                "-" => self.text_scale / 1.1,
                "0" => 1.0,
                _ => self.text_scale * 1.1,
            });
            self.toast(format!("Notebook text {:.0}%", self.text_scale * 100.0));
            cx.notify();
            return;
        }
        // ctrl+n: a fresh notebook, same as `:new`.
        if m.control && ks.key == "n" {
            self.comment = None;
            self.thread = None;
            self.ex_command("new", window);
            cx.notify();
            return;
        }

        // A comment being written: its own little vim.
        if let Some(c) = self.comment.as_mut() {
            if ks.key == "escape" && c.editor.mode == Mode::Normal && c.editor.pending_keys().is_empty() {
                self.comment = None;
                self.sel_from = None;
                cx.notify();
                return;
            }
            self.reveal_comment = true;
            match c.editor.handle(&key) {
                vim::Outcome::Send => {
                    let c = self.comment.take().unwrap();
                    let text = c.editor.text().trim().to_owned();
                    if text.is_empty() {
                        self.comment = Some(c);
                    } else {
                        self.thread = None;
                        self.sel_from = None;
                        // Dictating: the comment joins the transcript where it was made.
                        if let Some(d) = self.dictation.as_mut().filter(|_| matches!(self.voice, Voice::Recording(_))) {
                            d.note(c.excerpt, text);
                            self.toast("Comment added to the dictation");
                        } else {
                            self.editor.mode = Mode::Insert;
                            self.send(text, Some(("an earlier message in this thread".into(), c.excerpt)));
                        }
                    }
                }
                vim::Outcome::Quit => self.comment = None,
                _ => {}
            }
            cx.notify();
            return;
        }

        if m.control && matches!(ks.key.as_str(), "d" | "u" | "e" | "y") && self.editor.mode != Mode::Insert {
            let h = self.vh();
            let dy = match ks.key.as_str() {
                "d" => h * 0.5,
                "u" => -h * 0.5,
                "e" => 40.0,
                _ => -40.0,
            };
            self.glide_by(dy);
            cx.notify();
            return;
        }

        // The thread cursor: j/k walk the conversation, Enter comments there.
        if let Some(at) = self.thread {
            if self.editor.mode == Mode::Command {
                // `:` commands typed while in the thread go to the command line.
            } else {
                let pos = self.anchor_index.get(&at).copied();
                let text = self.anchor_text(at).to_owned();
                if matches!(ks.key.as_str(), "backspace" | "delete") {
                    self.delete_object(at);
                    cx.notify();
                    return;
                }
                match ch.as_str() {
                    "j" | "down" => self.vertical(true),
                    "k" | "up" => self.vertical(false),
                    "h" | "left" => self.caret = prev_char(&text, self.caret),
                    "l" | "right" => self.caret = next_char(&text, self.caret).min(last_char(&text)),
                    "0" | "^" | "home" => self.caret = 0,
                    "$" | "end" => self.caret = last_char(&text),
                    "w" => match word_fwd(&text, self.caret) {
                        Some(o) => self.caret = o,
                        None => {
                            self.step_anchor(true);
                        }
                    },
                    "b" => match word_back(&text, self.caret) {
                        Some(o) => self.caret = o,
                        None => {
                            if self.step_anchor(false) {
                                let t = self.anchor_text(self.thread.unwrap()).to_owned();
                                self.caret = word_back(&t, t.len()).unwrap_or(0);
                            }
                        }
                    },
                    "e" => self.caret = word_end(&text, self.caret),
                    "v" => self.toggle_selection(false),
                    "V" => self.toggle_selection(true),
                    "y" => {
                        let copied = self.selection_text().unwrap_or(text);
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(copied));
                        self.sel_from = None;
                        self.toast("Copied");
                    }
                    "escape" => self.sel_from = None,
                    "/" => self.open_search(),
                    "n" | "N" => self.search_again(ch == "n"),
                    "}" | "{" => {
                        let forward = ch == "}";
                        let here = pos.unwrap_or(0);
                        let target = if forward {
                            self.anchors.iter().skip(here + 1).find(|(a, _)| a.block != at.block).map(|(a, _)| *a)
                        } else {
                            let prev_block = self.anchors[..here].iter().rev().find(|(a, _)| a.block != at.block).map(|(a, _)| a.block);
                            prev_block.and_then(|b| self.anchors.iter().find(|(a, _)| a.block == b).map(|(a, _)| *a))
                        };
                        match target {
                            Some(t) => self.set_thread(Some(t)),
                            None if forward => self.set_thread(None),
                            None => {}
                        }
                    }
                    "g" => {
                        if self.g_pressed.is_some_and(|t| t.elapsed() < Duration::from_millis(600)) {
                            self.g_pressed = None;
                            if let Some((a, _)) = self.anchors.first() {
                                self.set_thread(Some(*a));
                            }
                        } else {
                            self.g_pressed = Some(Instant::now());
                        }
                    }
                    "G" => self.set_thread(None),
                    "enter" => self.open_comment(at),
                    "i" | "a" | "o" | "A" | "I" | "O" => match self.nb.blocks.get(at.block) {
                        // Back into a terminal that still runs.
                        Some(Block::Terminal { id, .. }) if self.terms.contains_key(id) => {
                            let id = *id;
                            self.enter_terminal(id);
                        }
                        _ => {
                            self.set_thread(None);
                            self.editor.mode = Mode::Insert;
                        }
                    },
                    ":" => {
                        self.editor.handle(&key);
                    }
                    _ => {}
                }
                cx.notify();
                return;
            }
        }

        // In the composer: k on its first line steps up into the conversation.
        if self.editor.mode == Mode::Normal && !m.control && self.editor.pending_keys().is_empty() {
            if ch == "/" {
                self.open_search();
                cx.notify();
                return;
            }
            if matches!(ch.as_str(), "k" | "up") && self.editor.row == 0 {
                if let Some((a, _)) = self.anchors.last() {
                    self.set_thread(Some(*a));
                    cx.notify();
                    return;
                }
            }
            if matches!(ch.as_str(), "{") {
                if let Some(last) = self.anchors.last().map(|(a, _)| a.block) {
                    let first = self.anchors.iter().find(|(a, _)| a.block == last).map(|(a, _)| *a);
                    self.set_thread(first);
                    cx.notify();
                    return;
                }
            }
            if ch == "g" && self.editor.lines.len() == 1 {
                if self.g_pressed.is_some_and(|t| t.elapsed() < Duration::from_millis(600)) {
                    self.g_pressed = None;
                    if let Some((a, _)) = self.anchors.first() {
                        self.set_thread(Some(*a));
                    }
                    cx.notify();
                    return;
                }
                self.g_pressed = Some(Instant::now());
            }
        }
        // Esc while dictating: throw the recording away.
        if matches!(self.voice, Voice::Recording(_)) && ks.key == "escape" {
            self.dictation = None;
            self.voice = Voice::Idle;
            self.toast("Recording dropped");
            cx.notify();
            return;
        }
        // Esc in normal mode lets go of the code being asked about.
        if self.code_ask.is_some() && ks.key == "escape" && self.editor.mode == Mode::Normal && self.editor.pending_keys().is_empty() {
            self.code_ask = None;
            cx.notify();
            return;
        }
        match self.editor.handle(&key) {
            vim::Outcome::None => {}
            vim::Outcome::Send => self.send_message(),
            // :q closes the side panel first, like the last split; again to leave.
            vim::Outcome::Quit if self.side_open() => self.close_side(),
            vim::Outcome::Quit => {
                self.save();
                cx.quit();
            }
            vim::Outcome::Command(cmd) => self.ex_command(&cmd, window),
        }
        self.nb.draft = self.editor.text();
        self.touch();
        if self.thread.is_none() {
            self.follow = true;
            self.reveal_cursor();
        }
        cx.notify();
    }

    /// Move the thread cursor (None: back to the composer) and keep it in view.
    fn set_thread(&mut self, at: Option<Anchor>) {
        self.thread = at;
        self.caret = 0;
        self.follow = at.is_none();
        match at {
            Some(a) => {
                let rect = {
                    let m = self.measured.borrow();
                    // Terminal lines far off screen aren't laid out: place them from the block's top.
                    m.anchors.get(&a).copied().or_else(|| match self.nb.blocks.get(a.block) {
                        Some(Block::Terminal { .. }) => m
                            .blocks
                            .get(a.block)
                            .map(|b| Rect::new(0.0, b.0 + TERM_HEAD + a.item as f32 * TERM_LH, col_w(), TERM_LH)),
                        _ => None,
                    })
                };
                if let Some(r) = rect {
                    let h = self.vh();
                    let here = self.scroll_target.filter(|t| *t != f32::MAX).unwrap_or(self.scroll);
                    if r.y < here + 90.0 {
                        self.scroll_target = Some((r.y - 120.0).max(0.0));
                    } else if r.y + r.h.min(h * 0.6) > here + h - 90.0 {
                        self.scroll_target = Some(r.y + r.h.min(h * 0.6) - h + 140.0);
                    }
                }
            }
            None => {
                self.sel_from = None;
                self.editor.mode = Mode::Normal;
                self.reveal_cursor();
            }
        }
    }

    /// Enter on a passage: a comment box opens right under it (as in syncpi).
    fn open_comment(&mut self, at: Anchor) {
        let excerpt = self.selection_text().unwrap_or_else(|| self.anchor_text(at).to_owned());
        let mut editor = Editor::new();
        editor.mode = Mode::Insert;
        self.comment = Some(CommentDraft { at, excerpt, editor });
        self.reveal_comment = true;
    }

    // ------------------------------------------------------------ selection

    /// Anchors whose text the cursor moves through character by character (a
    /// line of yours, a paragraph or heading of a reply, a terminal line);
    /// everything else (sketches, code, lists, drawings) is selected whole.
    fn is_text(&self, a: Anchor) -> bool {
        match self.nb.blocks.get(a.block) {
            Some(Block::User { .. }) | Some(Block::Terminal { .. }) => true,
            Some(Block::Agent { parts, .. }) => match parts.get(a.part) {
                Some(Part::Text(t)) => matches!(self.md(t).get(a.item), Some(Md::Heading(..) | Md::Paragraph(_))),
                _ => false,
            },
            _ => false,
        }
    }

    fn anchor_text(&self, a: Anchor) -> &str {
        self.anchor_index.get(&a).map_or("", |i| self.anchors[*i].1.as_str())
    }

    /// The selection in document order: (anchor index, from) .. (anchor index, to), `to` exclusive.
    fn selection(&self) -> Option<((usize, usize), (usize, usize))> {
        let (fa, fo) = self.sel_from?;
        let (i, j) = (*self.anchor_index.get(&fa)?, *self.anchor_index.get(&self.thread?)?);
        let (mut a, mut b) = ((i, fo), (j, self.caret));
        if b < a {
            std::mem::swap(&mut a, &mut b);
        }
        let len = |k: usize| self.anchors[k].1.len();
        if self.sel_lines || !self.is_text(self.anchors[a.0].0) {
            a.1 = 0;
        }
        b.1 = if self.sel_lines || !self.is_text(self.anchors[b.0].0) { len(b.0) } else { next_char(&self.anchors[b.0].1, b.1) };
        Some((a, b))
    }

    /// The part of an anchor's text that is selected.
    fn sel_range(&self, a: Anchor) -> Option<std::ops::Range<usize>> {
        let ((i0, o0), (i1, o1)) = self.selection()?;
        let i = *self.anchor_index.get(&a)?;
        (i0..=i1).contains(&i).then(|| (if i == i0 { o0 } else { 0 })..(if i == i1 { o1 } else { self.anchors[i].1.len() }))
    }

    fn selection_text(&self) -> Option<String> {
        let ((i0, o0), (i1, o1)) = self.selection()?;
        let parts: Vec<String> = (i0..=i1)
            .map(|i| {
                let t = &self.anchors[i].1;
                let (a, b) = (if i == i0 { o0 } else { 0 }, if i == i1 { o1 } else { t.len() });
                t.get(a.min(b)..b).unwrap_or(t).to_owned()
            })
            .collect();
        Some(parts.join("\n"))
    }

    /// The character under the cursor, when it's in this anchor's text.
    fn caret_range(&self, a: Anchor) -> Option<std::ops::Range<usize>> {
        if self.thread != Some(a) || self.term_focus.is_some() || !self.is_text(a) {
            return None;
        }
        let t = self.anchor_text(a);
        let o = self.caret.min(last_char(t));
        (o < t.len()).then(|| o..next_char(t, o))
    }

    /// A text the cursor moves through: selection and cursor painted in, layout kept for the mouse and j/k.
    fn text_el(&self, a: Anchor, text: String, runs: Vec<TextRun>, cursor: Option<std::ops::Range<usize>>) -> StyledText {
        let runs = mark_runs(runs, self.sel_range(a), self.caret_range(a).or(cursor));
        let st = StyledText::new(text).with_runs(runs);
        self.measured.borrow_mut().layouts.insert(a, st.layout().clone());
        st
    }

    /// The text offset under a screen point, in an anchor laid out last frame.
    fn index_at(&self, a: Anchor, at: gpui::Point<Pixels>) -> usize {
        let i = match self.measured.borrow().layouts.get(&a).map(|l| l.index_for_position(at)) {
            Some(Ok(i) | Err(i)) => i,
            None => 0,
        };
        i.min(last_char(self.anchor_text(a)))
    }

    /// j / k: the next visual line, inside a wrapped paragraph first, then the next passage.
    fn vertical(&mut self, down: bool) {
        let Some(at) = self.thread else { return };
        let layout = self.measured.borrow().layouts.get(&at).cloned();
        let here = layout.as_ref().and_then(|l| l.position_for_index(self.caret).map(|p| (l.clone(), p)));
        if let Some((l, p)) = &here {
            let lh = l.line_height();
            let b = l.bounds();
            let target = point(p.x, if down { p.y + lh * 1.5 } else { p.y - lh * 0.5 });
            if target.y > b.top() && target.y < b.bottom() {
                let (Ok(i) | Err(i)) = l.index_for_position(target);
                let i = i.min(last_char(self.anchor_text(at)));
                if i != self.caret {
                    self.caret = i;
                    return;
                }
            }
        }
        let Some(pos) = self.anchor_index.get(&at).copied() else { return };
        let next = if down { self.anchors.get(pos + 1) } else { pos.checked_sub(1).and_then(|k| self.anchors.get(k)) };
        match next.map(|(a, _)| *a) {
            Some(a) => {
                self.set_thread(Some(a));
                // Keep the column: land under (or over) where the cursor was.
                if let (Some((_, p)), Some(l)) = (&here, self.measured.borrow().layouts.get(&a)) {
                    let b = l.bounds();
                    let lh = l.line_height();
                    let y = if down { b.top() + lh * 0.5 } else { b.bottom() - lh * 0.5 };
                    let (Ok(i) | Err(i)) = l.index_for_position(point(p.x, y));
                    self.caret = i;
                }
                self.caret = self.caret.min(last_char(self.anchor_text(a)));
            }
            None if down => self.set_thread(None),
            None => {}
        }
    }

    fn step_anchor(&mut self, forward: bool) -> bool {
        let Some(pos) = self.thread.and_then(|a| self.anchor_index.get(&a).copied()) else { return false };
        let next = if forward { self.anchors.get(pos + 1) } else { pos.checked_sub(1).and_then(|k| self.anchors.get(k)) };
        match next.map(|(a, _)| *a) {
            Some(a) => {
                self.set_thread(Some(a));
                true
            }
            None => false,
        }
    }

    // ------------------------------------------------------------ search

    fn open_search(&mut self) {
        let origin = (self.thread, self.caret, self.sel_from, self.sel_lines, self.scroll, self.editor.mode);
        self.search = Some(Search { query: String::new(), hits: Vec::new(), sel: 0, origin });
    }

    fn search_hits(&self, query: &str) -> Vec<crate::search::Hit> {
        let texts: Vec<&str> = self.anchors.iter().map(|(_, t)| t.as_str()).collect();
        crate::search::find(&texts, query)
    }

    /// Where the thread cursor is, as (anchor index, offset); past the end when it's in the composer.
    fn thread_pos(&self, at: Option<Anchor>, caret: usize) -> (usize, usize) {
        at.and_then(|a| self.anchor_index.get(&a).copied()).map_or((usize::MAX, 0), |i| (i, caret))
    }

    /// Put the thread cursor on a match, selected, and scroll it to about a third of the way down the screen.
    fn show_hit(&mut self, h: crate::search::Hit) {
        let Some((a, text)) = self.anchors.get(h.at).cloned() else { return };
        self.thread = Some(a);
        self.follow = false;
        self.editor.mode = Mode::Normal;
        self.sel_from = Some((a, h.start));
        self.sel_lines = false;
        self.caret = prev_char(&text, h.end);
        if let Some(r) = self.measured.borrow().anchors.get(&a) {
            let y = r.y + r.h * h.start as f32 / text.len().max(1) as f32;
            self.scroll_target = Some((y - self.vh() * 0.35).clamp(0.0, self.max_scroll().max(0.0)));
        }
    }

    fn search_update(&mut self) {
        let Some(s) = self.search.as_ref() else { return };
        let hits = self.search_hits(&s.query);
        let (at, caret) = (s.origin.0, s.origin.1);
        let here = self.thread_pos(at, caret);
        // The first match from where the cursor was; from the composer, the latest one.
        let sel = hits.iter().position(|h| (h.at, h.start) >= here).unwrap_or(hits.len().saturating_sub(1));
        let hit = hits.get(sel).copied();
        let s = self.search.as_mut().unwrap();
        s.hits = hits;
        s.sel = sel;
        match hit {
            Some(h) => self.show_hit(h),
            None => self.restore_search_origin(),
        }
    }

    fn restore_search_origin(&mut self) {
        let Some(s) = self.search.as_ref() else { return };
        let (thread, caret, sel_from, sel_lines, scroll, mode) = s.origin;
        self.thread = thread;
        self.caret = caret;
        self.sel_from = sel_from;
        self.sel_lines = sel_lines;
        self.editor.mode = mode;
        self.follow = thread.is_none();
        self.scroll_target = Some(scroll);
    }

    fn search_key(&mut self, key: &vim::Key) {
        let Some(s) = self.search.as_mut() else { return };
        let n = s.hits.len();
        let step = |s: &mut Search, d: isize| {
            if n > 0 {
                s.sel = (s.sel as isize + d).rem_euclid(n as isize) as usize;
            }
        };
        match key.key.as_str() {
            "escape" => {
                self.restore_search_origin();
                self.search = None;
                return;
            }
            "enter" => {
                if n == 0 {
                    let q = s.query.clone();
                    self.restore_search_origin();
                    if !q.trim().is_empty() {
                        self.toast(format!("No match for “{q}”"));
                    }
                } else {
                    self.last_search = Some(s.query.clone());
                }
                self.search = None;
                return;
            }
            "up" => step(s, -1),
            "down" => step(s, 1),
            "tab" => step(s, if key.shift { -1 } else { 1 }),
            "p" | "k" if key.ctrl => step(s, -1),
            "n" | "j" if key.ctrl => step(s, 1),
            "u" if key.ctrl => {
                s.query.clear();
                return self.search_update();
            }
            "w" if key.ctrl => {
                let t = s.query.trim_end().len();
                s.query.truncate(s.query[..t].rfind(' ').map_or(0, |i| i + 1));
                return self.search_update();
            }
            "backspace" => {
                if s.query.pop().is_none() {
                    self.restore_search_origin();
                    self.search = None;
                    return;
                }
                return self.search_update();
            }
            _ => {
                if let Some(c) = key.ch.as_ref().filter(|c| !c.is_empty() && !key.ctrl && !key.alt) {
                    s.query.push_str(c);
                    return self.search_update();
                }
                return;
            }
        }
        let s = self.search.as_ref().unwrap();
        if let Some(h) = s.hits.get(s.sel).copied() {
            self.show_hit(h);
        }
    }

    /// n / N in the thread: the next (previous) match of the last search, round the end.
    fn search_again(&mut self, forward: bool) {
        let Some(q) = self.last_search.clone() else { return self.toast("No search yet: / searches") };
        let hits = self.search_hits(&q);
        if hits.is_empty() {
            return self.toast(format!("No match for “{q}”"));
        }
        // The cursor sits on the end of the shown match: step from its start.
        let start = self.sel_from.filter(|(a, _)| Some(*a) == self.thread).map_or(self.caret, |(_, o)| o);
        let here = self.thread_pos(self.thread, start);
        let h = if forward {
            hits.iter().find(|h| (h.at, h.start) > here).unwrap_or(&hits[0])
        } else {
            hits.iter().rev().find(|h| (h.at, h.start) < here).unwrap_or(&hits[hits.len() - 1])
        };
        self.show_hit(*h);
    }

    fn render_search(&self, w: f32, h: f32) -> Option<AnyElement> {
        let s = self.search.as_ref()?;
        let width = (col_w() * self.zoom + 40.0).clamp(320.0_f32.min(w - 24.0), (w - 24.0).max(200.0)).min(720.0);
        let chars = ((width - 90.0) / 7.2) as usize;
        let shown = 8;
        let from = s.sel.saturating_sub(shown / 2).min(s.hits.len().saturating_sub(shown));
        let count = match s.hits.len() {
            0 if s.query.trim().is_empty() => String::new(),
            0 => "no matches".to_owned(),
            n if n >= crate::search::LIMIT => format!("{} of {n}+", s.sel + 1),
            n => format!("{} of {n}", s.sel + 1),
        };
        let mut list = div().flex().flex_col();
        for (i, hit) in s.hits.iter().enumerate().skip(from).take(shown) {
            let Some((a, text)) = self.anchors.get(hit.at) else { continue };
            let who = match self.nb.blocks.get(a.block) {
                Some(Block::User { .. }) => "you",
                Some(Block::Agent { .. }) => "claude",
                Some(Block::Terminal { .. }) => "term",
                _ => "",
            };
            let (line, r) = crate::search::snippet(text, hit.start, hit.end, chars / 3, chars);
            let on = i == s.sel;
            let base = font(sans());
            let color = if on { p().ink } else { p().ink2 };
            let mut runs = Vec::new();
            for (len, hl) in [(r.start, false), (r.end - r.start, true), (line.len() - r.end, false)] {
                if len > 0 {
                    runs.push(if hl {
                        TextRun { background_color: Some(tint(p().accent, if on { 0x66 } else { 0x33 }).into()), ..plain_run(len, base.clone(), p().ink) }
                    } else {
                        plain_run(len, base.clone(), color)
                    });
                }
            }
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(6.0))
                    .when(on, |d| d.bg(rgb(p().sunken)))
                    .child(div().flex_none().w(px(44.0)).font_family(mono()).text_size(px(10.5)).text_color(rgb(p().faint)).child(who))
                    .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_size(px(13.0)).child(StyledText::new(line).with_runs(runs))),
            );
        }
        let head = div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(10.0))
            .pb(px(6.0))
            .child(div().font_family(mono()).text_size(px(13.0)).text_color(rgb(p().ink)).child(format!("/{}▏", s.query)))
            .child(div().font_family(mono()).text_size(px(11.0)).text_color(rgb(p().muted)).child(count));
        let hint = div()
            .px(px(10.0))
            .pt(px(6.0))
            .font_family(mono())
            .text_size(px(10.5))
            .text_color(rgb(p().faint))
            .child("↑↓ move · enter stays here · esc goes back");
        Some(
            div()
                .absolute()
                .left(px((w - width) / 2.0))
                .bottom(px(STATUS_H + 14.0))
                .w(px(width))
                .max_h(px(h * 0.6))
                .p(px(8.0))
                .rounded(px(12.0))
                .bg(rgb(p().card))
                .border_1()
                .border_color(rgb(p().card_border))
                .shadow_lg()
                .flex()
                .flex_col()
                .child(head)
                .when(!s.hits.is_empty(), |d| d.child(list))
                .child(hint)
                .into_any_element(),
        )
    }

    fn toggle_selection(&mut self, lines: bool) {
        let Some(at) = self.thread else { return };
        self.sel_from = if self.sel_from.is_some() && self.sel_lines == lines { None } else { Some((at, self.caret)) };
        self.sel_lines = lines;
    }

    // ------------------------------------------------------------ objects

    fn insert_block(&mut self, at: usize, block: Block) {
        self.nb.blocks.insert(at, block);
        for c in &mut self.nb.checkpoints {
            if c.block >= at {
                c.block += 1;
            }
        }
        if let Some(p) = &mut self.pending {
            if p.block >= at {
                p.block += 1;
            }
        }
    }

    fn remove_block(&mut self, at: usize) -> Block {
        let block = self.nb.blocks.remove(at);
        for c in &mut self.nb.checkpoints {
            if c.block > at {
                c.block -= 1;
            }
        }
        if let Some(p) = &mut self.pending {
            if p.block > at {
                p.block -= 1;
            }
        }
        block
    }

    fn terminal_block(&self, id: u64) -> Option<usize> {
        self.nb.blocks.iter().position(|b| matches!(b, Block::Terminal { id: t, .. } if *t == id))
    }

    /// ctrl+`: leave the terminal you're typing in, go back into the one under
    /// the cursor, or open a new one under the conversation.
    fn toggle_terminal(&mut self) {
        if self.term_focus.is_some() {
            self.leave_terminal();
            return;
        }
        if let Some(Block::Terminal { id, .. }) = self.thread.and_then(|a| self.nb.blocks.get(a.block)) {
            if self.terms.contains_key(id) {
                self.enter_terminal(*id);
                return;
            }
        }
        let id = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        let cols = ((COL_W - 2.0 * TERM_PAD - 2.0) / TERM_CELL).floor() as usize;
        match Terminal::spawn(cols, id) {
            Ok(t) => {
                self.terms.insert(id, t);
                // Above a reply that's still being written, which keeps streaming into the last block.
                let at = match self.nb.blocks.last() {
                    Some(Block::Agent { done: false, .. }) => self.nb.blocks.len() - 1,
                    _ => self.nb.blocks.len(),
                };
                self.insert_block(at, Block::Terminal { id, lines: Vec::new() });
                self.enter_terminal(id);
                self.scroll_target = Some(f32::MAX);
                self.touch();
            }
            Err(e) => self.toast(format!("Could not start a shell: {e}")),
        }
    }

    fn enter_terminal(&mut self, id: u64) {
        self.comment = None;
        self.sel_from = None;
        self.thread = None;
        self.term_focus = Some(id);
    }

    /// Esc: the terminal becomes text on the page, the cursor on its last line.
    fn leave_terminal(&mut self) {
        let Some(id) = self.term_focus.take() else { return };
        self.editor.mode = Mode::Normal;
        self.anchors = self.compute_anchors();
        self.anchor_index = self.anchors.iter().enumerate().map(|(i, (a, _))| (*a, i)).collect();
        let block = self.terminal_block(id);
        let last = block.and_then(|b| self.anchors.iter().rev().find(|(a, _)| a.block == b).map(|(a, _)| *a));
        match last {
            Some(a) => self.set_thread(Some(a)),
            None => self.set_thread(None),
        }
    }

    /// Backspace on an object: a drawing or a terminal goes (ctrl+z brings it back).
    fn delete_object(&mut self, at: Anchor) {
        let prev = self
            .anchor_index
            .get(&at)
            .and_then(|i| self.anchors[..*i].iter().rev().find(|(a, _)| a.block != at.block))
            .map(|(a, _)| *a);
        if at.block == INK_BLOCK {
            let Some(ids) = self.ink_groups.iter().find(|g| g.key as usize == at.item).map(|g| g.ids.clone()) else { return };
            self.history.checkpoint(&self.nb.ink);
            self.nb.ink.retain(|s| !ids.contains(&s.id));
            self.last_ink_change = Some(Instant::now());
            self.toast("Drawing removed (ctrl+z brings it back)");
        } else if let Some(Block::Terminal { .. }) = self.nb.blocks.get(at.block) {
            let block = self.remove_block(at.block);
            if let Some((_, Block::Terminal { id, .. })) = self.removed.replace((at.block, block)) {
                self.terms.remove(&id);
            }
            self.toast("Terminal removed (ctrl+z brings it back)");
        } else {
            return;
        }
        self.comment = None;
        self.sel_from = None;
        self.set_thread(prev);
        self.touch();
    }

    /// The page's strokes as drawings: each stroke joins a recent drawing it
    /// was drawn near, both in place (60 px) and in time (4 s).
    fn compute_ink_groups(&self) -> Vec<InkGroup> {
        let mut groups: Vec<InkGroup> = Vec::new();
        for s in &self.nb.ink {
            let (_, b) = s.shape();
            let r = Rect::new(b[0], b[1], b[2] - b[0], b[3] - b[1]);
            let t = self.nb.ink_times.get(&s.origin).copied();
            let n = groups.len();
            let near = |g: &InkGroup| {
                let dx = (g.rect.x - (r.x + r.w)).max(r.x - (g.rect.x + g.rect.w)).max(0.0);
                let dy = (g.rect.y - (r.y + r.h)).max(r.y - (g.rect.y + g.rect.h)).max(0.0);
                dx.hypot(dy) < 60.0
            };
            let join = groups.iter().enumerate().rev().take(8).find(|(k, g)| {
                g.by_agent == s.by_agent
                    && near(g)
                    && match (t, g.t) {
                        (Some(a), Some(b)) => (a - b).abs() < 4.0,
                        // Ink from before times were kept: only the drawing just before it.
                        _ => k + 1 == n,
                    }
            });
            match join.map(|(k, _)| k) {
                Some(k) => {
                    let g = &mut groups[k];
                    g.ids.push(s.id);
                    let (x1, y1) = ((g.rect.x + g.rect.w).max(r.x + r.w), (g.rect.y + g.rect.h).max(r.y + r.h));
                    g.rect.x = g.rect.x.min(r.x);
                    g.rect.y = g.rect.y.min(r.y);
                    g.rect.w = x1 - g.rect.x;
                    g.rect.h = y1 - g.rect.y;
                    if let Some(t) = t {
                        g.t = Some(g.t.map_or(t, |x| x.max(t)));
                    }
                }
                None => groups.push(InkGroup { key: s.origin, ids: vec![s.id], rect: r, t, by_agent: s.by_agent }),
            }
        }
        groups
    }

    fn ex_command(&mut self, cmd: &str, _window: &mut Window) {
        match cmd {
            "auto" | "listen" => self.toggle_auto_reply(),
            "stop" | "abort" => {
                let _ = self.agent.send(ToAgent::Abort);
                self.toast("Stopped");
            }
            "inkclear" | "clearink" => {
                self.history.checkpoint(&self.nb.ink);
                self.nb.ink.clear();
                self.nb.notes.clear();
                self.toast("Ink cleared (ctrl+z brings it back)");
            }
            "new" | "enew" => self.switch_notebook(None),
            "list" | "list notebooks" | "notebooks" | "ls" | "nb" | "buffers" => self.toggle_notebooks(),
            "top" => self.scroll_target = Some(0.0),
            "side" => self.open_side(true),
            "progress" | "skills" => self.show_progress(true),
            "code" => self.open_code(None, true),
            c if c.starts_with("code ") || c.starts_with("e ") || c.starts_with("edit ") => {
                let path = c.split_once(' ').map_or("", |(_, p)| p.trim()).to_owned();
                self.open_code(Some(&path), true);
            }
            "config" | "settings" | "set" | "font" | "fonts" | "theme" => self.config = Some(ConfigMenu { row: 0, picker: None }),
            "dark" => self.set_dark(true),
            "fingers" => {
                self.set_finger_draw(!self.finger_draw);
                self.toast(if self.finger_draw { "Fingers draw too" } else { "Only the pen draws; fingers scroll" });
            }
            "light" => self.set_dark(false),
            "book" | "read" => {
                self.book_command("");
            }
            c if c.starts_with("book ") || c.starts_with("read ") => {
                self.book_command(&c[5..]);
            }
            other => self.toast(format!("Not a command: :{other}  (tab completes; try :w :q :new :list :book :code :config)")),
        }
    }

    // ------------------------------------------------------------- notebooks

    fn toggle_notebooks(&mut self) {
        self.notebooks = match self.notebooks {
            Some(_) => None,
            None => {
                self.nb.update_activity();
                let entries = notebook::list(&self.nb);
                let sel = entries.iter().position(|e| e.open).unwrap_or(0) + 1;
                Some(NotebookList { entries, sel, confirm: None })
            }
        };
    }

    /// The × on a row (or x / d): ask first.
    fn ask_delete(&mut self, row: usize) {
        if let Some(list) = self.notebooks.as_mut().filter(|_| row >= 1) {
            list.sel = row;
            list.confirm = Some(row);
        }
    }

    /// Delete the notebook the list asked about. It goes to the trash folder (data dir/trash), not
    /// gone for good; deleting the open one leaves a new notebook open.
    fn confirm_delete(&mut self, yes: bool) {
        let Some(row) = self.notebooks.as_mut().and_then(|l| l.confirm.take()) else { return };
        if !yes {
            return;
        }
        let dir = notebook::data_dir();
        let trash = dir.join("trash");
        let _ = std::fs::create_dir_all(&trash);
        let Some(entry) = self.notebooks.as_ref().and_then(|l| l.entries.get(row - 1)) else { return };
        if entry.open {
            if self.agent_busy {
                return self.toast("Wait for the reply (or :stop it) before deleting this notebook");
            }
            let title = notebook::title_of(&self.nb.blocks);
            let name = self.nb.file.clone().unwrap_or_else(notebook::new_file_name);
            let _ = self.nb.save(&trash.join(&name));
            let _ = std::fs::remove_file(dir.join(&name));
            // The next notebook in the list takes its place (a new one only when none is left), and this
            // one is not put back in the list on the way out.
            let next = self.notebooks.as_ref().and_then(|l| l.entries.iter().find(|e| !e.open)).map(|e| e.file.clone());
            self.nb = Notebook { version: 2, ..Notebook::default() };
            self.switch_notebook(next);
            self.toast(format!("Deleted “{title}”"));
            return;
        }
        let (name, title) = (entry.file.clone(), entry.title.clone());
        match std::fs::rename(dir.join(&name), trash.join(&name)) {
            Ok(()) => {
                if let Some(list) = self.notebooks.as_mut() {
                    list.entries.remove(row - 1);
                    list.sel = list.sel.min(list.entries.len());
                }
                self.toast(format!("Deleted “{title}”"));
            }
            Err(e) => self.toast(format!("Could not delete it: {e}")),
        }
    }

    /// Open a row of the notebook list.
    fn open_row(&mut self, row: usize) {
        let file = if row == 0 {
            None
        } else {
            let Some(entry) = self.notebooks.as_ref().and_then(|l| l.entries.get(row - 1)) else { return };
            if entry.open {
                self.notebooks = None;
                return;
            }
            Some(entry.file.clone())
        };
        self.switch_notebook(file);
    }

    /// Put the open notebook away and open another (`None`: a new one). Each keeps its own conversation
    /// with the agent; the code editor stays as it is.
    fn switch_notebook(&mut self, file: Option<String>) {
        if self.agent_busy {
            return self.toast("Wait for the reply (or :stop it) before changing notebooks");
        }
        self.flush_anims();
        self.save();
        let dir = notebook::data_dir();
        let empty = self.nb.blocks.is_empty() && self.nb.ink.is_empty() && self.nb.notes.is_empty() && self.nb.draft.is_empty();
        if !empty {
            let name = self.nb.file.clone().unwrap_or_else(notebook::new_file_name);
            self.nb.file = Some(name.clone());
            if let Err(e) = self.nb.save(&dir.join(&name)) {
                return self.toast(format!("Could not put this notebook away: {e}"));
            }
        }
        let (mut nb, toast) = match &file {
            Some(f) => {
                let path = dir.join(f);
                if !path.exists() {
                    return self.toast(format!("{f} is gone"));
                }
                let nb = Notebook::load(&path);
                let title = notebook::title_of(&nb.blocks);
                (nb, format!("Opened “{title}”"))
            }
            None => (Notebook { version: 2, ..Notebook::default() }, "A new notebook".to_owned()),
        };
        nb.file = file;
        // From before notebooks kept their own conversations: the agent starts from its transcript.
        let handoff = (nb.conversation.is_none() && !nb.blocks.is_empty()).then(|| notebook::transcript(&nb.blocks));
        let _ = self.agent.send(ToAgent::Open { conversation: nb.conversation.clone(), handoff });
        self.nb = nb;
        self.timeline_pending = None;
        self.refresh_timeline();
        self.notebooks = None;
        self.restore_side();
        self.terms.clear();
        self.term_focus = None;
        self.removed = None;
        self.thread = None;
        self.comment = None;
        self.sel_from = None;
        self.code_ask = None;
        self.confirm = None;
        self.tools_open.clear();
        self.tools_turned.clear();
        self.history = History::default();
        *self.sent_ink.borrow_mut() = None;
        self.editor.set_text(&self.nb.draft);
        self.editor.row = self.editor.lines.len() - 1;
        self.editor.col = self.editor.lines[self.editor.row].len();
        self.editor.mode = Mode::Insert;
        *self.measured.borrow_mut() = Measured::default();
        self.reveal_transcript = false;
        self.opening_notebook = true;
        self.keep_view = None;
        self.momentum = 0.0;
        self.pad_last = None;
        self.scroll_target = None;
        self.follow = true;
        self.save();
        self.toast(toast);
    }

    /// Keys while the notebook list is open.
    fn notebooks_key(&mut self, key: &vim::Key) {
        let Some(list) = self.notebooks.as_mut() else { return };
        let last = list.entries.len();
        // Asking whether to delete: y deletes, anything else keeps it.
        if list.confirm.is_some() {
            return self.confirm_delete(key.key == "y" || key.key == "enter");
        }
        match key.key.as_str() {
            "x" | "d" | "delete" | "backspace" => {
                let row = list.sel;
                self.ask_delete(row);
            }
            "escape" | "q" => self.notebooks = None,
            "j" | "down" | "tab" => list.sel = (list.sel + 1).min(last),
            "k" | "up" => list.sel = list.sel.saturating_sub(1),
            "g" | "home" => list.sel = 0,
            "G" | "end" => list.sel = last,
            "n" => self.open_row(0),
            "enter" | "l" | "space" => {
                let row = list.sel;
                self.open_row(row);
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------- config

    fn set_text_scale(&mut self, scale: f32) {
        self.anchor_view();
        self.text_scale = scale.clamp(0.6, 2.0);
        save_setting("text_scale", json!(self.text_scale));
    }

    /// What's in the middle of the screen stays there while the text rewraps (a new size, a new width).
    fn anchor_view(&mut self) {
        if self.opening_notebook {
            return;
        }
        let fy = (self.viewport.1 - STATUS_H) / 2.0;
        let y = self.scroll + fy / self.zoom;
        let blocks = self.measured.borrow().blocks.clone();
        let at = blocks.iter().rposition(|(top, _)| *top <= y).map(|i| {
            let (top, h) = blocks[i];
            (i, if y < top + h { (y - top) / h.max(1.0) } else { 1.0 + (y - top - h) * self.zoom })
        });
        self.keep_view = at.map(|(i, frac)| (i, frac, fy, 4));
    }

    fn set_side_scale(&mut self, scale: f32) {
        self.side_scale = scale.clamp(0.6, 2.0);
        save_setting("side_text_scale", json!(self.side_scale));
    }

    fn set_finger_draw(&mut self, on: bool) {
        self.finger_draw = on;
        save_setting("finger_draw", json!(on));
    }

    fn set_dark(&mut self, on: bool) {
        theme::set_dark(on);
        // Highlighted code keeps its token colors: parse it again for the new paper.
        self.md_cache.borrow_mut().clear();
        save_setting("theme", json!(if on { "dark" } else { "light" }));
    }

    fn set_font(&mut self, role: theme::Role, name: SharedString) {
        save_setting(role.key(), json!(name.as_ref()));
        theme::set_family(role, name);
    }

    /// Switch the agent to another model (from its next reply) and remember it for the next launch.
    fn set_model(&mut self, id: &str) {
        if self.model.as_deref() == Some(id) {
            return;
        }
        save_setting("model", json!(id));
        let _ = self.agent.send(ToAgent::SetModel(id.to_owned()));
        self.toast(format!("Model: {}", self.model_name(id)));
    }

    fn model_name(&self, id: &str) -> SharedString {
        self.models.iter().find(|(m, _)| m == id).map_or_else(|| SharedString::from(id.to_owned()), |(_, n)| n.clone())
    }

    /// Step the model row through the models on offer (h / l).
    fn cycle_model(&mut self, forward: bool) {
        let n = self.models.len();
        if n == 0 {
            return self.toast("No models yet: the agent hasn't started".to_owned());
        }
        let here = self.models.iter().position(|(m, _)| Some(m.as_ref()) == self.model.as_deref());
        let next = match (here, forward) {
            (Some(i), true) => (i + 1) % n,
            (Some(i), false) => (i + n - 1) % n,
            (None, true) => 0,
            (None, false) => n - 1,
        };
        let id = self.models[next].0.clone();
        self.set_model(&id);
    }

    fn load_font_names(&mut self, window: &mut Window) {
        if !self.font_names.is_empty() {
            return;
        }
        let mut names: Vec<String> = window
            .text_system()
            .all_font_names()
            .into_iter()
            .filter(|n| !n.starts_with('.') && !n.is_empty())
            .collect();
        names.sort_by_key(|n| n.to_lowercase());
        names.dedup();
        self.font_names = Rc::new(names.into_iter().map(SharedString::from).collect());
    }

    /// What a picker shows, as (value, label), best matches of its query first.
    fn picker_matches(&self, picker: &Picker) -> Vec<(SharedString, SharedString)> {
        let all: Vec<(SharedString, SharedString)> = match picker.kind {
            PickKind::Font(_) => self.font_names.iter().map(|n| (n.clone(), n.clone())).collect(),
            PickKind::Model => self.models.clone(),
        };
        let q = picker.query.trim().to_lowercase();
        if q.is_empty() {
            return all;
        }
        let mut hits: Vec<(bool, (SharedString, SharedString))> = all
            .into_iter()
            .filter_map(|(value, label)| {
                let (v, l) = (value.to_lowercase(), label.to_lowercase());
                (v.contains(&q) || l.contains(&q)).then(|| (!(l.starts_with(&q) || v.starts_with(&q)), (value, label)))
            })
            .collect();
        hits.sort_by_key(|(later, _)| *later);
        hits.into_iter().map(|(_, hit)| hit).collect()
    }

    /// Step a font row through every family on the machine (h / l).
    fn cycle_font(&mut self, role: theme::Role, forward: bool, window: &mut Window) {
        self.load_font_names(window);
        let n = self.font_names.len();
        if n == 0 {
            return;
        }
        let here = self.font_names.iter().position(|f| *f == theme::family(role));
        let next = match (here, forward) {
            (Some(i), true) => (i + 1) % n,
            (Some(i), false) => (i + n - 1) % n,
            (None, true) => 0,
            (None, false) => n - 1,
        };
        let name = self.font_names[next].clone();
        self.set_font(role, name);
    }

    fn open_picker(&mut self, kind: PickKind, window: &mut Window) {
        let (before, sel) = match kind {
            PickKind::Font(role) => {
                self.load_font_names(window);
                let before = theme::family(role);
                let sel = self.font_names.iter().position(|f| *f == before).unwrap_or(0);
                (before, sel)
            }
            PickKind::Model => {
                if self.models.is_empty() {
                    return self.toast("No models yet: the agent hasn't started".to_owned());
                }
                let before = SharedString::from(self.model.clone().unwrap_or_default());
                let sel = self.models.iter().position(|(m, _)| *m == before).unwrap_or(0);
                (before, sel)
            }
        };
        if let Some(c) = &mut self.config {
            c.picker = Some(Picker { kind, query: String::new(), sel, before });
        }
    }

    /// Change the value on a row: `dir` is -1 / +1 (h / l), 0 activates it (Enter).
    fn config_change(&mut self, row: ConfigRow, dir: i32, window: &mut Window) {
        match row {
            ConfigRow::Theme => self.set_dark(!theme::dark()),
            ConfigRow::Messages => self.set_show_messages(!self.show_messages),
            ConfigRow::Fingers => self.set_finger_draw(!self.finger_draw),
            ConfigRow::Font(role) if dir == 0 => self.open_picker(PickKind::Font(role), window),
            ConfigRow::Font(role) => self.cycle_font(role, dir > 0, window),
            ConfigRow::Model if dir == 0 => self.open_picker(PickKind::Model, window),
            ConfigRow::Model => self.cycle_model(dir > 0),
            ConfigRow::Size => {
                let to = match dir {
                    0 => 1.0,
                    d if d > 0 => self.text_scale * 1.1,
                    _ => self.text_scale / 1.1,
                };
                self.set_text_scale(to);
            }
        }
    }

    /// Put a row back to how it ships.
    fn config_reset(&mut self, row: ConfigRow) {
        match row {
            ConfigRow::Theme => self.set_dark(false),
            ConfigRow::Messages => self.set_show_messages(true),
            ConfigRow::Fingers => self.set_finger_draw(false),
            ConfigRow::Font(role) => self.set_font(role, SharedString::new_static(role.default_family())),
            ConfigRow::Size => self.set_text_scale(1.0),
            ConfigRow::Model => self.set_model(DEFAULT_MODEL),
        }
    }

    /// The value under the picker's cursor.
    fn picker_selected(&self) -> Option<SharedString> {
        let picker = self.config.as_ref()?.picker.as_ref()?;
        let matches = self.picker_matches(picker);
        matches.get(picker.sel.min(matches.len().saturating_sub(1))).map(|(value, _)| value.clone())
    }

    /// Keep the picked value; or, with `keep` false, put the old one back.
    fn close_picker(&mut self, keep: bool) {
        let selected = self.picker_selected();
        let Some(picker) = self.config.as_mut().and_then(|c| c.picker.take()) else { return };
        match (picker.kind, keep) {
            (PickKind::Font(role), true) => self.set_font(role, theme::family(role)),
            (PickKind::Font(role), false) => theme::set_family(role, picker.before),
            (PickKind::Model, true) => {
                if let Some(id) = selected {
                    self.set_model(&id);
                }
            }
            (PickKind::Model, false) => {}
        }
    }

    /// Preview the family under the picker's cursor (fonts only: a model can't be previewed).
    fn picker_preview(&mut self) {
        let Some(PickKind::Font(role)) = self.config.as_ref().and_then(|c| c.picker.as_ref()).map(|p| p.kind) else { return };
        if let Some(name) = self.picker_selected() {
            theme::set_family(role, name);
        }
    }

    fn config_key(&mut self, key: &vim::Key, window: &mut Window) {
        let Some(c) = &self.config else { return };
        if let Some(last) = c.picker.as_ref().map(|p| self.picker_matches(p).len().saturating_sub(1)) {
            let Some(picker) = self.config.as_mut().and_then(|c| c.picker.as_mut()) else { return };
            match key.key.as_str() {
                "escape" => return self.close_picker(false),
                "enter" => return self.close_picker(true),
                "down" | "tab" => picker.sel = (picker.sel + 1).min(last),
                "n" | "j" if key.ctrl => picker.sel = (picker.sel + 1).min(last),
                "up" => picker.sel = picker.sel.saturating_sub(1),
                "p" | "k" if key.ctrl => picker.sel = picker.sel.saturating_sub(1),
                "pagedown" => picker.sel = (picker.sel + 8).min(last),
                "pageup" => picker.sel = picker.sel.saturating_sub(8),
                "backspace" => {
                    picker.query.pop();
                    picker.sel = 0;
                }
                _ => match &key.ch {
                    Some(ch) if !key.ctrl && !ch.is_empty() => {
                        picker.query.push_str(ch);
                        picker.sel = 0;
                    }
                    _ => return,
                },
            }
            return self.picker_preview();
        }
        let n = CONFIG_ROWS.len();
        let at = c.row;
        let row = CONFIG_ROWS[at];
        let mut go = |to: usize| {
            if let Some(c) = &mut self.config {
                c.row = to;
            }
        };
        match key.key.as_str() {
            "escape" | "q" => self.config = None,
            "j" | "down" | "tab" => go((at + 1) % n),
            "k" | "up" => go((at + n - 1) % n),
            "h" | "left" => self.config_change(row, -1, window),
            "l" | "right" => self.config_change(row, 1, window),
            "enter" | "space" => self.config_change(row, 0, window),
            "r" => self.config_reset(row),
            _ => {}
        }
    }

    /// `}` / `{`: scroll to the next / previous message.
    fn jump_block(&mut self, forward: bool) {
        let tops: Vec<f32> = {
            let m = self.measured.borrow();
            self.nb
                .blocks
                .iter()
                .zip(m.blocks.iter())
                .filter(|(b, _)| !matches!(b, Block::Space { .. }))
                .map(|(_, (t, _))| (t - 70.0).max(0.0))
                .chain(m.blocks.get(self.nb.blocks.len()).map(|(t, _)| (t + 200.0 - self.vh()).max(0.0)))
                .collect()
        };
        let here = self.scroll_target.filter(|t| *t != f32::MAX).unwrap_or(self.scroll);
        let next = if forward {
            tops.iter().copied().filter(|t| *t > here + 4.0).fold(None, |a: Option<f32>, t| Some(a.map_or(t, |a| a.min(t))))
        } else {
            tops.iter().copied().filter(|t| *t < here - 4.0).fold(None, |a: Option<f32>, t| Some(a.map_or(t, |a| a.max(t))))
        };
        if let Some(t) = next {
            self.follow = false;
            self.scroll_target = Some(t.min(self.max_scroll()));
        }
    }

    /// Keep the editor cursor on screen.
    fn reveal_cursor(&mut self) {
        let Some(top) = self.composer_top() else { return };
        let y = top + self.cursor_vrow() as f32 * EDITOR_LH;
        let h = self.vh();
        if y < self.scroll + 60.0 {
            self.scroll_target = Some((y - 120.0).max(0.0));
        } else if y + EDITOR_LH > self.scroll + h - 90.0 {
            self.scroll_target = Some(y + EDITOR_LH - h + 160.0);
        }
    }

    fn cursor_vrow(&self) -> usize {
        cursor_row(&self.rows, &self.editor)
    }

    fn click_editor(&mut self, x: f32, y: f32) -> bool {
        let (sx, sy) = self.measured.borrow().editor_origin;
        let z = self.zoom;
        if y < sy || x < sx - EDITOR_GUTTER * z || x > sx + col_w() * z {
            return false;
        }
        let vrow = ((y - sy) / (EDITOR_LH * z)).floor() as usize;
        let Some(&(line, start, end)) = self.rows.get(vrow) else { return false };
        let Some(xs) = self.line_xs.get(line) else { return false };
        let target = x - sx + xs[start];
        let col = (start..=end)
            .min_by(|&a, &b| (xs[a] - target).abs().total_cmp(&(xs[b] - target).abs()))
            .unwrap_or(start);
        self.editor.row = line;
        self.editor.col = col.min(self.editor.lines[line].len());
        true
    }

    fn tick(&mut self, _cx: &mut Context<Self>) -> bool {
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f32().min(0.05);
        self.last_tick = now;
        // GPUI on Wayland sends pixel deltas without an end phase.
        if let Some((last, at)) = self.pad_last {
            if now.duration_since(last) >= Duration::from_millis(24) {
                self.pad_last = None;
                if self.scroll_target.is_none() && !self.pen_down && self.gesture.is_none() {
                    self.momentum = self.motion.release(at) / self.zoom;
                }
            }
        }
        let mut dirty = self.animate();
        if let Some(side) = &self.side {
            let sliding = side.since.elapsed().as_secs_f32() < SIDE_SLIDE + 0.05;
            dirty |= sliding;
            if !sliding && !side.open {
                self.side = None;
                dirty = true;
            }
        }
        // The send button held long enough: start dictating, there and then (the release won't send).
        if let Some(t) = self.send_press {
            if !self.send_long && t.elapsed() >= LONG_PRESS {
                self.send_long = true;
                match self.voice {
                    Voice::Idle => self.start_dictation(),
                    Voice::Recording(_) => self.stop_dictation(),
                    Voice::Transcribing => {}
                }
                dirty = true;
            }
        }
        // The dictation: take transcribed pieces; once stopped and all in, into the composer.
        if let Some(session) = self.dictation.as_mut() {
            session.poll();
            if session.finished() {
                let session = self.dictation.take().unwrap();
                let (text, error) = session.transcript();
                self.voice = Voice::Idle;
                self.dictated.extend(session.marks.iter().cloned());
                if let Some(e) = error {
                    self.toast(e);
                }
                if text.trim().is_empty() {
                    self.toast("Didn't catch anything");
                } else {
                    self.insert_dictation(&text);
                }
                dirty = true;
            }
        }
        // The recording's clock, once a second.
        if let Voice::Recording(since) = self.voice {
            let ms = since.elapsed().as_millis() % 1000;
            dirty |= ms < 16;
        }
        // The book: pages rendered as they come into view, the glide, the reading log, the agent's marks fading.
        let reading = self.side_open() && self.window_active;
        let view = self.book_view();
        if let Some(b) = self.book.as_mut() {
            b.set_dark(self.book_look.dark(theme::dark()));
            dirty |= b.tick(view, reading && view.is_some());
        }
        // The code editor: autosave after a pause, take changes made on disk, fade the agent's edit flashes.
        let mut note = None;
        let mut saved = false;
        if let Some(doc) = self.code.as_mut() {
            if doc.changed_at.is_some_and(|t| t.elapsed() > Duration::from_millis(1500)) && doc.editor.mode != Mode::Insert {
                match doc.save() {
                    Ok(()) => saved = true,
                    Err(e) => {
                        doc.changed_at = None;
                        note = Some(e);
                    }
                }
                dirty = true;
            }
            if self.code_checked.elapsed() > Duration::from_secs(1) {
                self.code_checked = Instant::now();
                if let Some(m) = doc.check_disk() {
                    note = Some(m);
                    dirty = true;
                }
            }
            if !doc.flash.is_empty() {
                doc.flash.retain(|f| f.2.elapsed() < Duration::from_millis(2200));
                dirty = true;
            }
        }
        if let Some(m) = note {
            self.toast(m);
        }
        if saved {
            self.touch(); // the notebook no longer needs to keep the unsaved text
        }
        // The comment box being written stays on screen: its bottom (where you type), or its top if it's taller than the view.
        if self.reveal_comment && self.comment.is_some() {
            if let Some((top, bottom)) = self.measured.borrow().comment {
                self.reveal_comment = false;
                let h = self.vh();
                let here = self.scroll_target.filter(|t| *t != f32::MAX).unwrap_or(self.scroll);
                if bottom > here + h - 40.0 || top < here + 40.0 {
                    self.scroll_target = Some((bottom - h + 80.0).min(top - 80.0).max(0.0));
                    self.follow = false;
                    dirty = true;
                }
            }
        }
        let mut ended = Vec::new();
        let mut typed_output = false;
        for (id, t) in &mut self.terms {
            if t.refresh() {
                dirty = true;
                typed_output |= self.term_focus == Some(*id);
                self.save_at.get_or_insert(Instant::now() + Duration::from_secs(2));
            }
            if t.exited() {
                ended.push(*id);
            }
        }
        for id in ended {
            let Some(t) = self.terms.remove(&id) else { continue };
            if let Some(Block::Terminal { lines, .. }) = self.terminal_block(id).and_then(|i| self.nb.blocks.get_mut(i)) {
                *lines = t.snapshot().lines.clone();
            }
            if self.term_focus == Some(id) {
                self.leave_terminal();
                self.toast("The shell exited");
            }
            self.touch();
        }
        // Keep the line being typed on in view.
        if typed_output {
            if let Some((i, t)) = self.term_focus.and_then(|id| Some((self.terminal_block(id)?, self.terms.get(&id)?))) {
                let snap = t.snapshot();
                let line = snap.cursor.map_or(snap.lines.len(), |c| c.0);
                let top = self.measured.borrow().blocks.get(i).map(|b| b.0);
                if let Some(top) = top {
                    let y = top + TERM_HEAD + (line + 1) as f32 * TERM_LH;
                    let here = self.scroll_target.filter(|t| *t != f32::MAX).unwrap_or(self.scroll);
                    if y > here + self.vh() - 40.0 {
                        self.scroll_target = Some(y - self.vh() + 120.0);
                    }
                }
            }
        }
        if let Some((_, at)) = &self.toast {
            if at.elapsed() > Duration::from_millis(2800) {
                self.toast = None;
                dirty = true;
            }
        }
        // Follow the conversation as it grows.
        if self.follow && (self.agent_busy || !self.anims.is_empty()) {
            if let Some(top) = self.composer_top() {
                let want = (top + 220.0 - self.vh()).max(0.0);
                let current = self.scroll_target.filter(|t| *t != f32::MAX).unwrap_or(self.scroll);
                if want > current + 24.0 {
                    self.scroll_target = Some(want);
                }
            }
        }
        if let Some(target) = self.scroll_target {
            let target = if target == f32::MAX {
                match self.composer_top() {
                    Some(top) => (top + 260.0 - self.vh()).max(0.0),
                    None => return true,
                }
            } else {
                target
            };
            let k = 1.0 - (-dt * 11.0).exp();
            let next = self.scroll + (target - self.scroll) * k;
            if (target - next).abs() < 0.5 {
                self.scroll = target;
                self.scroll_target = None;
            } else {
                self.scroll = next;
            }
            dirty = true;
        } else if self.momentum.abs() > 15.0 {
            let max = self.max_scroll().max(self.scroll);
            let dy = crate::motion::coast(&mut self.momentum, dt);
            self.scroll = (self.scroll + dy).clamp(0.0, max);
            if self.scroll <= 0.0 || self.scroll >= max {
                self.momentum = 0.0;
            }
            dirty = true;
        }
        // Writing with the pen: every 3 s, once the pen has rested a moment,
        // ask Jev whether this pause deserves an answer. No pen ink, no call.
        if self.listen
            && self.pen_new_ink
            && matches!(self.voice, Voice::Idle)
            && !self.pen_down
            && !self.code_pen
            && !self.agent_busy
            && self.jev_pending.is_none()
            && self.pen_lift_at.is_some_and(|t| t.elapsed() > Duration::from_millis(1200))
            && self.last_jev.is_none_or(|t| t.elapsed() > Duration::from_secs(3))
        {
            if self.jev.is_some() {
                self.ask_jev();
            } else if let Some(note) = self.jev_note.take() {
                self.toast(format!("Pause detection is off: {note}"));
            }
            dirty = true;
        }
        if self.save_at.is_some_and(|t| Instant::now() >= t) {
            self.save();
        }
        dirty
    }

    fn save(&mut self) {
        self.save_at = None;
        self.nb.draft = self.editor.text();
        for b in &mut self.nb.blocks {
            if let Block::Terminal { id, lines } = b {
                if let Some(t) = self.terms.get(id) {
                    *lines = t.snapshot().lines.clone();
                }
            }
        }
        let origins: HashSet<u64> = self.nb.ink.iter().map(|s| s.origin).collect();
        self.nb.ink_times.retain(|k, _| origins.contains(k));
        let open = self.side_open();
        let on_progress = open && self.progress_shown();
        if let Some(map) = self.nb.skills.as_mut() {
            map.open = on_progress;
        }
        self.nb.code = self.code.as_ref().map(|d| d.saved(open));
        self.nb.book = self.book.as_ref().map(|b| b.path.to_string_lossy().into_owned());
        self.nb.side = Some(
            match self.face().filter(|_| open) {
                Some(Face::Code) => "code",
                Some(Face::Book) => "book",
                Some(Face::Progress) => "progress",
                None => "closed",
            }
            .to_owned(),
        );
        self.nb.update_activity();
        if let Err(e) = self.nb.save(&notebook::path()) {
            self.toast(format!("Could not save: {e}"));
        }
    }
}

/// Whether a message still has a dictation's `[mark N]` tag.
fn body_has_tag(text: &str, n: usize) -> bool {
    text.contains(&dictation::mark_tag(n))
}

/// Text with a dictation's tags drawn as tags: ‹1› as a terracotta pill, ↳“passage” greyed on a tint.
/// Only colour and background change, never the font, so the editor's cursor stays where it was measured.
fn tag_runs(text: &str, base: &Font, color: u32) -> Vec<TextRun> {
    let plain = |len: usize| plain_run(len, base.clone(), color);
    let styled = |len: usize, fg: u32, bg: gpui::Rgba| TextRun { background_color: Some(bg.into()), ..plain_run(len, base.clone(), fg) };
    let mut runs = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mark = rest.find('‹').filter(|&i| rest[i..].find('›').is_some_and(|j| rest[i + '‹'.len_utf8()..i + j].chars().all(|c| c.is_ascii_digit()) && j > '‹'.len_utf8()));
        let note = rest.find(dictation::NOTE).filter(|&i| rest[i..].starts_with(&format!("{}“", dictation::NOTE)) && rest[i..].find('”').is_some());
        let next = match (mark, note) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let Some(at) = next else {
            runs.push(plain(rest.len()));
            break;
        };
        if at > 0 {
            runs.push(plain(at));
        }
        let tail = &rest[at..];
        let len = if Some(at) == mark {
            let len = tail.find('›').unwrap() + '›'.len_utf8();
            runs.push(styled(len, p().paper, rgb(p().terra)));
            len
        } else {
            let len = tail.find('”').unwrap() + '”'.len_utf8();
            runs.push(styled(len, p().muted, tint(p().accent, 0x1c)));
            len
        };
        rest = &tail[len..];
    }
    runs
}

/// Jev rejects large images: fit the longest side in 1024 px, dimensions a
/// multiple of 32.
fn fit_for_jev(png: &[u8]) -> Option<Vec<u8>> {
    let img = image::load_from_memory(png).ok()?;
    let (w, h) = (img.width() as f32, img.height() as f32);
    let k = (1024.0 / w.max(h)).min(1.0);
    let round = |v: f32| (((v * k) / 32.0).round().max(1.0) * 32.0) as u32;
    let img = img.resize_exact(round(w), round(h), image::imageops::FilterType::Triangle);
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png).ok()?;
    Some(out)
}

fn bring_to_front(window: &mut Window) {
    window.activate_window();
    let pid = format!("pid:{}", std::process::id());
    std::thread::spawn(move || crate::bridge::hypr_focus(&pid));
}

fn settings_path() -> PathBuf {
    notebook::data_dir().join("settings.json")
}

fn load_settings() -> Value {
    std::fs::read_to_string(settings_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}))
}

fn save_setting(key: &str, value: Value) {
    let mut s = load_settings();
    if !s.is_object() {
        s = json!({});
    }
    s[key] = value;
    let _ = std::fs::create_dir_all(notebook::data_dir());
    let _ = std::fs::write(settings_path(), s.to_string());
}

/// The choices tab goes through on a `:` line, the one in it marked (a few either side of it).
fn completions(cycle: Option<&crate::complete::Cycle>) -> Option<gpui::Div> {
    let c = cycle?;
    let labels = c.labels();
    let from = c.at.saturating_sub(3);
    let shown = labels.iter().enumerate().skip(from).take(8);
    let mut row = div().flex().items_center().min_w_0().overflow_hidden().gap(px(4.0)).font_family(mono()).text_size(px(11.0));
    if from > 0 {
        row = row.child(div().text_color(rgb(p().faint)).child("…"));
    }
    for (i, l) in shown {
        let on = i == c.at;
        row = row.child(
            div()
                .flex_none()
                .px(px(5.0))
                .rounded(px(4.0))
                .when(on, |d| d.bg(rgb(p().sunken)))
                .text_color(rgb(if on { p().ink } else { p().muted }))
                .child(l.clone()),
        );
    }
    if from + 8 < labels.len() {
        row = row.child(div().text_color(rgb(p().faint)).child(format!("+{}", labels.len() - from - 8)));
    }
    Some(row)
}

fn abs(rect: Rect) -> gpui::Div {
    div()
        .absolute()
        .left(px(rect.x))
        .top(px(rect.y))
        .w(px(rect.w))
        .h(px(rect.h))
}

/// A zero-cost element that reports where it was laid out.
fn probe(f: impl FnOnce(Bounds<Pixels>) + 'static) -> impl IntoElement {
    canvas(move |bounds, _, _| f(bounds), |_, _, _, _| {})
        .absolute()
        .top(px(0.0))
        .left(px(0.0))
        .size_full()
}

fn screen_rect(b: Bounds<Pixels>) -> Rect {
    Rect::new(
        f32::from(b.origin.x),
        f32::from(b.origin.y),
        f32::from(b.size.width),
        f32::from(b.size.height),
    )
}

/// Soft-wrapped layout of an editor's lines in proportional text:
/// rows of (line, start char, end char) and the x of every char boundary.
fn editor_layout(window: &mut Window, editor: &Editor, width: f32) -> (Vec<(usize, usize, usize)>, Vec<Vec<f32>>) {
    let base = font(sans());
    let fs = zp(EDITOR_FONT);
    let width = width * zoom();
    let mut rows = Vec::new();
    let mut line_xs = Vec::new();
    for (li, line) in editor.lines.iter().enumerate() {
        let s: String = line.iter().collect();
        let xs: Vec<f32> = if s.is_empty() {
            vec![0.0]
        } else {
            let run = TextRun {
                len: s.len(),
                font: base.clone(),
                color: hsla(p().ink),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let shaped = window.text_system().shape_line(s.clone().into(), fs, &[run], None);
            let mut xs = Vec::with_capacity(line.len() + 1);
            let mut byte = 0;
            xs.push(0.0);
            for c in line {
                byte += c.len_utf8();
                xs.push(f32::from(shaped.x_for_index(byte)));
            }
            xs
        };
        let n = line.len();
        if n == 0 {
            rows.push((li, 0, 0));
        }
        let mut start = 0;
        while start < n {
            let mut end = start + 1;
            while end < n && xs[end + 1] - xs[start] <= width {
                end += 1;
            }
            if end < n {
                if let Some(sp) = (start + 1..=end).rev().find(|&k| line[k - 1] == ' ') {
                    end = sp;
                }
            }
            rows.push((li, start, end));
            start = end;
        }
        line_xs.push(xs);
    }
    (rows, line_xs)
}

/// Keep the page still if the last dictated line is already visible.
fn transcript_scroll_target(scroll: f32, height: f32, y: f32) -> Option<f32> {
    if y < scroll {
        Some((y - EDITOR_LH).max(0.0))
    } else if y + EDITOR_LH > scroll + height {
        Some(y + 2.0 * EDITOR_LH - height)
    } else {
        None
    }
}

fn cursor_row(rows: &[(usize, usize, usize)], editor: &Editor) -> usize {
    rows.iter()
        .rposition(|&(line, start, _)| line == editor.row && start <= editor.col)
        .unwrap_or(0)
}

/// The text of an editor with its vim cursor (bar in insert, block in normal)
/// and visual selection.
fn editor_view(
    editor: &Editor,
    rows: &[(usize, usize, usize)],
    line_xs: &[Vec<f32>],
    show_cursor: bool,
    placeholder: &str,
) -> gpui::Div {
    let mode = editor.mode;
    let cv = cursor_row(rows, editor);
    let (_, cstart, _) = rows.get(cv).copied().unwrap_or((editor.row, 0, 0));
    let xs = &line_xs[editor.row.min(line_xs.len() - 1)];
    let cx_ = xs.get(editor.col).copied().unwrap_or(0.0) - xs.get(cstart).copied().unwrap_or(0.0);
    let cw = xs.get(editor.col + 1).copied().map(|x1| x1 - xs[editor.col]).unwrap_or(8.0).max(6.0);
    let cy = cv as f32 * EDITOR_LH;

    let mut text = div().relative().flex_1().min_w_0().flex().flex_col();
    if let Some(((r0, c0), (r1, c1))) = editor.selection() {
        for (vi, &(li, start, end)) in rows.iter().enumerate() {
            if li < r0 || li > r1 {
                continue;
            }
            let a = if li == r0 { c0.max(start) } else { start };
            let b = if li == r1 { (c1 + 1).min(end.max(start + 1)) } else { end.max(start + 1) };
            if b > a {
                let xs = &line_xs[li];
                let x0 = xs[a.min(xs.len() - 1)] - xs[start];
                let x1 = xs.get(b).copied().unwrap_or(xs[xs.len() - 1] + 8.0) - xs[start];
                text = text.child(
                    div()
                        .absolute()
                        .left(px(x0))
                        .top(zp(vi as f32 * EDITOR_LH + 2.0))
                        .w(px((x1 - x0).max(4.0)))
                        .h(zp(EDITOR_LH - 4.0))
                        .rounded(zp(3.0))
                        .bg(tint(p().accent, 0x26)),
                );
            }
        }
    }
    if show_cursor && mode != Mode::Command {
        let cursor = if mode == Mode::Insert {
            div().absolute().left(px(cx_ - 1.0)).top(zp(cy + 3.0)).w(px(2.0)).h(zp(EDITOR_LH - 6.0)).bg(rgb(p().accent))
        } else {
            div().absolute().left(px(cx_)).top(zp(cy + 3.0)).w(px(cw)).h(zp(EDITOR_LH - 6.0)).rounded(zp(2.0)).bg(tint(p().accent, 0x55))
        };
        text = text.child(cursor);
    }
    for &(li, start, end) in rows {
        let s: String = editor.lines[li][start..end].iter().collect();
        let row = div().h(zp(EDITOR_LH)).whitespace_nowrap();
        text = text.child(if s.is_empty() {
            row.child(" ".to_owned())
        } else if s.contains('‹') || s.contains(dictation::NOTE) {
            let runs = tag_runs(&s, &font(sans()), p().ink);
            row.child(StyledText::new(s).with_runs(runs))
        } else {
            row.child(s)
        });
    }
    if editor.lines.len() == 1 && editor.is_empty() && mode == Mode::Insert && !placeholder.is_empty() {
        text = text.child(
            div()
                .absolute()
                .left(zp(1.0))
                .top(zp(0.0))
                .h(zp(EDITOR_LH))
                .text_color(rgb(p().faint))
                .child(placeholder.to_owned()),
        );
    }
    text.text_size(zp(EDITOR_FONT)).line_height(zp(EDITOR_LH)).text_color(rgb(p().ink))
}

// ---------------------------------------------------------------- markdown

fn rich_runs(r: &Rich, base: &Font, color: u32) -> Vec<TextRun> {
    let mut cuts = vec![0, r.text.len()];
    for (range, _) in &r.spans {
        cuts.push(range.start);
        cuts.push(range.end);
    }
    cuts.sort_unstable();
    cuts.dedup();
    let mut runs = Vec::new();
    for w in cuts.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a == b {
            continue;
        }
        let span = r
            .spans
            .iter()
            .find(|(range, _)| range.start <= a && b <= range.end)
            .map(|(_, s)| *s)
            .unwrap_or_default();
        let mut f = if span.code { font(mono()) } else { base.clone() };
        if span.bold {
            f = weighted(&base.family, FontWeight::SEMIBOLD);
        }
        if span.italic {
            f.style = FontStyle::Italic;
        }
        runs.push(TextRun {
            len: b - a,
            font: f,
            color: hsla(if span.link {
                p().accent
            } else if span.code {
                p().ink2
            } else {
                color
            }),
            background_color: span.code.then(|| rgb(p().sunken).into()),
            underline: span.link.then(|| UnderlineStyle {
                thickness: px(1.0),
                color: Some(hsla(p().terra)),
                wavy: false,
            }),
            strikethrough: None,
        });
    }
    runs
}

fn rich(r: &Rich, base: &Font, color: u32) -> StyledText {
    StyledText::new(r.text.clone()).with_runs(rich_runs(r, base, color))
}

/// A block's text, for quoting it in a comment.
// ---- moving through text: byte offsets on char boundaries, vim's word classes

fn next_char(t: &str, o: usize) -> usize {
    let o = o.min(t.len());
    t[o..].chars().next().map_or(t.len(), |c| o + c.len_utf8())
}

fn prev_char(t: &str, o: usize) -> usize {
    t[..o.min(t.len())].char_indices().next_back().map_or(0, |(i, _)| i)
}

fn last_char(t: &str) -> usize {
    prev_char(t, t.len())
}

fn char_class(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if c.is_alphanumeric() || c == '_' {
        1
    } else {
        2
    }
}

/// `w`: the start of the next word, if there is one on this text.
fn word_fwd(t: &str, o: usize) -> Option<usize> {
    let mut it = t[o.min(t.len())..].char_indices().map(|(i, c)| (o + i, char_class(c))).peekable();
    let start = it.peek()?.1;
    let mut seen_gap = start == 0;
    for (i, class) in it {
        if class == 0 {
            seen_gap = true;
        } else if seen_gap || class != start {
            return Some(i);
        }
    }
    None
}

/// `b`: the start of the word before the cursor, if there is one on this text.
fn word_back(t: &str, o: usize) -> Option<usize> {
    let before: Vec<(usize, u8)> = t[..o.min(t.len())].char_indices().map(|(i, c)| (i, char_class(c))).collect();
    let mut k = before.len();
    while k > 0 && before[k - 1].1 == 0 {
        k -= 1;
    }
    if k == 0 {
        return None;
    }
    let class = before[k - 1].1;
    while k > 0 && before[k - 1].1 == class {
        k -= 1;
    }
    Some(before[k].0)
}

/// `e`: the last char of this or the next word.
fn word_end(t: &str, o: usize) -> usize {
    let chars: Vec<(usize, u8)> = t.char_indices().map(|(i, c)| (i, char_class(c))).collect();
    let mut k = chars.iter().position(|(i, _)| *i >= o).unwrap_or(chars.len()) + 1;
    while k < chars.len() && chars[k].1 == 0 {
        k += 1;
    }
    if k >= chars.len() {
        return last_char(t);
    }
    let class = chars[k].1;
    while k + 1 < chars.len() && chars[k + 1].1 == class {
        k += 1;
    }
    chars[k].0
}

/// Paint a selection and the cursor into a text's runs.
fn mark_runs(runs: Vec<TextRun>, sel: Option<std::ops::Range<usize>>, caret: Option<std::ops::Range<usize>>) -> Vec<TextRun> {
    let cuts: Vec<usize> = sel.iter().chain(caret.iter()).flat_map(|r| [r.start, r.end]).collect();
    if cuts.is_empty() {
        return runs;
    }
    let mut out = Vec::new();
    let mut at = 0;
    for run in runs {
        let end = at + run.len;
        let mut points: Vec<usize> = cuts.iter().copied().filter(|c| *c > at && *c < end).collect();
        points.extend([at, end]);
        points.sort_unstable();
        points.dedup();
        for w in points.windows(2) {
            let (a, b) = (w[0], w[1]);
            let mut r = run.clone();
            r.len = b - a;
            if caret.as_ref().is_some_and(|c| c.start <= a && b <= c.end) {
                r.background_color = Some(hsla(p().ink));
                r.color = hsla(p().paper);
            } else if sel.as_ref().is_some_and(|s| s.start <= a && b <= s.end) {
                r.background_color = Some(tint(p().accent, 0x38).into());
            }
            out.push(r);
        }
        at = end;
    }
    out
}

fn plain_run(len: usize, f: Font, color: u32) -> TextRun {
    TextRun { len, font: f, color: hsla(color), background_color: None, underline: None, strikethrough: None }
}

fn md_plain(b: &Md) -> String {
    match b {
        Md::Heading(_, r) | Md::Paragraph(r) => r.text.clone(),
        Md::List { items, .. } => items
            .iter()
            .map(|item| item.iter().map(md_plain).collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join("\n"),
        Md::Quote(inner) => inner.iter().map(md_plain).collect::<Vec<_>>().join("\n"),
        Md::Code { lines, .. } => lines
            .iter()
            .map(|l| l.iter().map(|t| t.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n"),
        Md::Svg { .. } => "(the diagram)".into(),
        Md::Pending(t) => t.clone(),
        Md::Table { header, rows } => std::iter::once(header)
            .chain(rows.iter())
            .map(|r| r.iter().map(|c| c.text.as_str()).collect::<Vec<_>>().join(" | "))
            .collect::<Vec<_>>()
            .join("\n"),
        Md::Rule => String::new(),
    }
}

fn md_blocks(blocks: &[Md], depth: usize) -> Vec<AnyElement> {
    let body = font(sans());
    blocks
        .iter()
        .map(|b| match b {
            Md::Heading(level, r) => {
                let size = match level {
                    // syncpi's .prose h1/h2/h3
                    1 => 22.0,
                    2 => 19.0,
                    3 => 16.5,
                    _ => 15.0,
                };
                let f = weighted(serif(), FontWeight::MEDIUM);
                div()
                    .mt(zp(if *level <= 2 { 12.0 } else { 6.0 }))
                    .text_size(zp(size))
                    .line_height(zp(size * 1.25))
                    .child(rich(r, &f, p().ink))
                    .into_any_element()
            }
            Md::Paragraph(r) => div()
                .text_size(zp(15.0))
                .line_height(zp(24.75))
                .child(rich(r, &body, p().ink))
                .into_any_element(),
            Md::List { start, items } => div()
                .flex()
                .flex_col()
                .gap(zp(3.0))
                .children(items.iter().enumerate().map(|(i, item)| {
                    let marker = match start {
                        Some(s) => format!("{}.", s + i as u64),
                        None => if depth % 2 == 0 { "•" } else { "◦" }.to_owned(),
                    };
                    div()
                        .flex()
                        .child(
                            div()
                                .flex_none()
                                .w(zp(22.0))
                                .text_size(zp(15.0))
                                .line_height(zp(24.75))
                                .text_color(rgb(p().muted))
                                .child(marker),
                        )
                        .child(div().flex_1().min_w_0().flex().flex_col().gap(zp(3.0)).children(md_blocks(item, depth + 1)))
                }))
                .into_any_element(),
            Md::Quote(inner) => div()
                .pl(zp(12.0))
                .border_l_2()
                .border_color(rgb(p().rule_strong))
                .text_color(rgb(p().ink2))
                .flex()
                .flex_col()
                .gap_2()
                .children(md_blocks(inner, depth))
                .into_any_element(),
            Md::Code { lang, lines } => div()
                .relative()
                .rounded(zp(8.0))
                .bg(rgb(p().code_bg))
                .px(zp(12.0))
                .py(zp(10.0))
                .font_family(mono())
                .text_size(zp(12.5))
                .line_height(zp(19.5))
                .when(!lang.is_empty(), |d| {
                    d.child(
                        div()
                            .absolute()
                            .top(zp(6.0))
                            .right(zp(10.0))
                            .text_size(zp(9.5))
                            .text_color(rgb(p().faint))
                            .child(lang.to_uppercase()),
                    )
                })
                .children(lines.iter().map(|tokens| {
                    if tokens.is_empty() {
                        return div().h(zp(19.5)).into_any_element();
                    }
                    let text: String = tokens.iter().map(|t| t.text.as_str()).collect();
                    let runs = tokens
                        .iter()
                        .map(|t| {
                            let mut f = if t.bold { weighted(mono(), FontWeight::MEDIUM) } else { font(mono()) };
                            if t.italic {
                                f.style = FontStyle::Italic;
                            }
                            TextRun {
                                len: t.text.len(),
                                font: f,
                                color: hsla(t.color),
                                background_color: None,
                                underline: None,
                                strikethrough: None,
                            }
                        })
                        .collect();
                    div().child(StyledText::new(text).with_runs(runs)).into_any_element()
                }))
                .into_any_element(),
            Md::Svg { path, width, height } => {
                // Shrunk to fit the column (narrower when the text is large or the side panel wide).
                let k = ((col_w() - 26.0) / width.max(1.0)).min(1.0);
                div()
                    .flex()
                    .child(
                        div()
                            .p(zp(12.0))
                            .rounded(zp(10.0))
                            .bg(rgb(p().surface))
                            .border_1()
                            .border_color(rgb(p().rule))
                            .child(img(path.clone()).w(zp(width * k)).h(zp(height * k))),
                    )
                    .into_any_element()
            }
            Md::Pending(text) => div()
                .font_family(serif())
                .italic()
                .text_size(zp(14.0))
                .text_color(rgb(p().muted))
                .child(text.clone())
                .with_animation(
                    ("pending", text.len()),
                    Animation::new(Duration::from_millis(1200)).repeat().with_easing(pulsating_between(0.35, 1.0)),
                    |el, t| el.opacity(t),
                )
                .into_any_element(),
            Md::Table { header, rows } => {
                let cell = |r: &Rich, head: bool| {
                    let f = if head { weighted(sans(), FontWeight::SEMIBOLD) } else { font(sans()) };
                    div()
                        .flex_1()
                        .px(zp(10.0))
                        .py(zp(6.0))
                        .text_size(zp(14.0))
                        .line_height(zp(21.0))
                        .child(rich(r, &f, p().ink))
                };
                div()
                    .flex()
                    .flex_col()
                    .rounded(zp(8.0))
                    .border_1()
                    .border_color(rgb(p().rule))
                    .overflow_hidden()
                    .child(div().flex().bg(rgb(p().sunken)).children(header.iter().map(|r| cell(r, true))))
                    .children(rows.iter().map(|row| {
                        div()
                            .flex()
                            .border_t_1()
                            .border_color(rgb(p().rule))
                            .children(row.iter().map(|r| cell(r, false)))
                    }))
                    .into_any_element()
            }
            Md::Rule => div().my_2().h(zp(1.0)).bg(rgb(p().rule)).into_any_element(),
        })
        .collect()
}

// ---------------------------------------------------------------- render

fn paint_strokes(window: &mut Window, strokes: &[&Stroke], dx: f32, dy: f32, scale: f32, clip: Option<(f32, f32)>) {
    for s in strokes {
        let (outline, b) = s.shape();
        if let Some((top, bottom)) = clip {
            if b[3] < top - 20.0 || b[1] > bottom + 20.0 {
                continue;
            }
        }
        ui::paint_polygon_at(window, &outline, dx, dy, scale, theme::ink(s.color), s.alpha());
    }
}

/// A stroke ready to paint: its cached outline and look.
type Painted = (std::rc::Rc<Vec<(f32, f32)>>, u32, f32);

fn note_el(note: &Note, x: f32, y: f32) -> AnyElement {
    div()
        .absolute()
        .left(px(x))
        .top(px(y))
        .max_w(zp(if note.badge { 320.0 } else { 460.0 }))
        .font_family(serif())
        .italic()
        .text_size(zp(note.size))
        .line_height(zp(note.size * 1.3))
        .text_color(rgb(note.color))
        .child(note.text.clone())
        .into_any_element()
}

impl Pad {
    fn md(&self, text: &str) -> Rc<Vec<Md>> {
        let key = hash(text);
        if let Some(b) = self.md_cache.borrow().get(&key) {
            return b.clone();
        }
        let blocks = Rc::new(markdown::parse(text));
        let mut cache = self.md_cache.borrow_mut();
        if cache.len() > 400 {
            cache.clear();
        }
        cache.insert(key, blocks.clone());
        blocks
    }

    /// "You" / "Claude" as in syncpi's thread: a who label, then the body.
    /// Your messages are marked with a blue dot (in line with their first line) rather than a name.
    fn you() -> gpui::Div {
        div()
            .flex_none()
            .h(zp(24.0))
            .flex()
            .items_center()
            .child(div().w(zp(8.0)).h(zp(8.0)).rounded_full().bg(rgb(p().user)))
    }

    /// Every place the thread cursor can stop, in reading order.
    fn compute_anchors(&self) -> Vec<(Anchor, String)> {
        let mut out = Vec::new();
        for (i, block) in self.nb.blocks.iter().enumerate() {
            match block {
                Block::User { text, .. } => {
                    for (l, line) in text.split('\n').enumerate() {
                        if !line.trim().is_empty() {
                            out.push((Anchor { block: i, part: 0, item: l }, line.to_owned()));
                        }
                    }
                }
                Block::Agent { parts, .. } => {
                    for (pi, part) in parts.iter().enumerate() {
                        match part {
                            Part::Text(t) => {
                                for (j, b) in self.md(t).iter().enumerate() {
                                    let plain = md_plain(b);
                                    if !plain.trim().is_empty() {
                                        out.push((Anchor { block: i, part: pi, item: j }, plain));
                                    }
                                }
                            }
                            Part::Sketch { .. } => out.push((Anchor { block: i, part: pi, item: 0 }, "(the sketch in your reply)".into())),
                            Part::Tool { .. } | Part::Space { .. } => {}
                        }
                    }
                }
                Block::Figure { prompt, .. } => out.push((Anchor { block: i, part: 0, item: 0 }, prompt.clone())),
                Block::Terminal { id, lines } => {
                    let lines = self.terms.get(id).map_or(lines, |t| &t.snapshot().lines);
                    for (l, line) in lines.iter().enumerate() {
                        let text = terminal::plain(line);
                        if !text.trim().is_empty() {
                            out.push((Anchor { block: i, part: 0, item: l }, text));
                        }
                    }
                }
                Block::Space { .. } => {}
            }
        }
        // Drawings on the page take their place among the passages by height.
        let m = self.measured.borrow();
        let y_of = |a: &Anchor| m.anchors.get(a).map(|r| r.y).or_else(|| m.blocks.get(a.block).map(|b| b.0)).unwrap_or(f32::MAX);
        for g in &self.ink_groups {
            let at = out.iter().position(|(a, _)| a.block != INK_BLOCK && y_of(a) > g.rect.y).unwrap_or(out.len());
            let who = if g.by_agent { "my" } else { "your" };
            let text = format!(
                "({who} drawing on the page at x={:.0}..{:.0}, y={:.0}..{:.0})",
                g.rect.x,
                g.rect.x + g.rect.w,
                g.rect.y,
                g.rect.y + g.rect.h
            );
            out.insert(at, (Anchor { block: INK_BLOCK, part: 0, item: g.key as usize }, text));
        }
        out
    }

    /// A passage the thread cursor can land on: measured, highlighted when
    /// the cursor is there, with the comment box under it when one is open.
    fn anchored(&self, a: Anchor, el: impl IntoElement) -> AnyElement {
        let m = self.measured.clone();
        let (scroll, z, half_w) = (self.scroll, self.zoom, self.viewport.0 / 2.0);
        let object = !self.is_text(a);
        let focused = object && self.thread == Some(a) && self.term_focus.is_none();
        let mut d = div().relative();
        if focused || (object && self.sel_range(a).is_some()) {
            d = d
                .child(
                    div()
                        .absolute()
                        .left(zp(-12.0))
                        .right(zp(-12.0))
                        .top(zp(-2.0))
                        .bottom(zp(-2.0))
                        .rounded(zp(6.0))
                        .bg(tint(p().accent, 0x0f)),
                )
                .when(focused, |d| d.child(div().absolute().left(zp(-12.0)).top(zp(1.0)).bottom(zp(1.0)).w(zp(3.0)).rounded(zp(1.5)).bg(rgb(p().accent))));
        }
        d = d.child(el).child(probe(move |b| {
            let r = screen_rect(b);
            let doc = Rect::new((r.x - half_w) / z, r.y / z + scroll, r.w / z, r.h / z);
            m.borrow_mut().anchors.insert(a, doc);
        }));
        let mut col = div().flex().flex_col().child(d);
        if let Some(c) = self.comment.as_ref().filter(|c| c.at == a) {
            col = col.child(self.comment_box(c));
        }
        col.into_any_element()
    }

    /// The comment being written on a selection, with what it quotes.
    fn comment_box(&self, c: &CommentDraft) -> gpui::Div {
        let (rows, xs) = &self.comment_rows;
        let m = self.measured.clone();
        let (scroll, z) = (self.scroll, self.zoom);
        div()
            .relative()
            // Its own type, also inside a terminal: the editor's cursor is placed for IBM Plex Sans.
            .font_family(sans())
            .text_size(zp(EDITOR_FONT))
            .line_height(zp(EDITOR_LH))
            .text_color(rgb(p().ink_dark))
            .whitespace_normal()
            .child(probe(move |b| {
                let r = screen_rect(b);
                m.borrow_mut().comment = Some((r.y / z + scroll, (r.y + r.h) / z + scroll));
            }))
                    .mt(zp(8.0))
                    .mb(zp(6.0))
                    .p(zp(10.0))
                    .rounded(zp(8.0))
                    .bg(rgb(p().surface))
                    .border_1()
                    .border_color(rgb(p().rule))
                    .flex()
                    .flex_col()
                    .gap(zp(6.0))
                    .child(
                        div()
                            .pl(zp(10.0))
                            .border_l_2()
                            .border_color(rgb(p().accent))
                            .text_size(zp(13.5))
                            .line_height(zp(20.0))
                            .text_color(rgb(p().ink2))
                            .line_clamp(3)
                            .child(c.excerpt.clone()),
                    )
                    .child(editor_view(&c.editor, rows, xs, self.window_active, "Comment on this…"))
                    .child(div().text_size(zp(11.5)).text_color(rgb(p().faint)).child("ctrl⏎ comments · esc twice cancels"))
    }

    /// A heading or paragraph of a reply, as md_blocks draws it, with the cursor and selection painted in.
    fn md_text(&self, a: Anchor, b: &Md) -> Option<AnyElement> {
        Some(match b {
            Md::Heading(level, r) => {
                let size = match level {
                    // syncpi's .prose h1/h2/h3
                    1 => 22.0,
                    2 => 19.0,
                    3 => 16.5,
                    _ => 15.0,
                };
                let runs = rich_runs(r, &weighted(serif(), FontWeight::MEDIUM), p().ink);
                div()
                    .mt(zp(if *level <= 2 { 12.0 } else { 6.0 }))
                    .text_size(zp(size))
                    .line_height(zp(size * 1.25))
                    .child(self.text_el(a, r.text.clone(), runs, None))
                    .into_any_element()
            }
            Md::Paragraph(r) => div()
                .text_size(zp(15.0))
                .line_height(zp(24.75))
                .child(self.text_el(a, r.text.clone(), rich_runs(r, &font(sans()), p().ink), None))
                .into_any_element(),
            _ => return None,
        })
    }

    /// An inline terminal: the live screen while its shell runs, the saved transcript after.
    fn render_terminal(&self, i: usize, id: u64, saved: &[terminal::TermLine]) -> AnyElement {
        let live = self.terms.get(&id);
        let (lines, cursor) = match live {
            Some(t) => (t.snapshot().lines.as_slice(), t.snapshot().cursor),
            None => (saved, None),
        };
        let focused = self.term_focus == Some(id);
        let shell = std::env::var("SHELL").ok().and_then(|s| s.rsplit('/').next().map(str::to_owned)).unwrap_or_else(|| "shell".into());
        let status = if focused {
            "esc leaves"
        } else if live.is_some() {
            "i or ctrl+` to type · ⌫ removes"
        } else {
            "ended · ⌫ removes"
        };
        let header = div()
            .h(zp(TERM_HEAD))
            .px(zp(TERM_PAD))
            .flex()
            .items_center()
            .justify_between()
            .child(div().font_family(mono()).italic().text_size(zp(12.0)).text_color(rgb(p().muted)).child(shell))
            .child(div().text_size(zp(11.5)).text_color(rgb(p().faint)).child(status));
        // Only the lines near the view are built; the rest are spacers.
        let top = self.measured.borrow().blocks.get(i).map(|b| b.0 + TERM_HEAD);
        let n = lines.len();
        let (lo, hi) = match top {
            Some(t) if n > 80 => {
                let lo = (((self.scroll - 600.0 - t) / TERM_LH).floor().max(0.0) as usize).min(n);
                let hi = (((self.scroll + self.vh() + 600.0 - t) / TERM_LH).ceil().max(0.0) as usize).clamp(lo, n);
                (lo, hi)
            }
            _ => (0, n),
        };
        let mut body = div()
            .px(zp(TERM_PAD))
            .pb(zp(10.0))
            .flex()
            .flex_col()
            .font_family(mono())
            .text_size(zp(TERM_FONT))
            .line_height(zp(TERM_LH))
            .text_color(rgb(p().ink));
        if lo > 0 {
            body = body.child(div().flex_none().h(zp(lo as f32 * TERM_LH)));
        }
        for (l, line) in lines.iter().enumerate().take(hi).skip(lo) {
            let a = Anchor { block: i, part: 0, item: l };
            let mut row = div().relative().flex_none().h(zp(TERM_LH)).whitespace_nowrap();
            let mut text: String = line.iter().map(|s| s.text.as_str()).collect();
            let has_text = !text.trim().is_empty();
            let mut runs: Vec<TextRun> = line
                .iter()
                .map(|s| TextRun {
                    background_color: s.bg.map(|b| rgb(b).into()),
                    ..plain_run(s.text.len(), if s.bold { weighted(mono(), FontWeight::MEDIUM) } else { font(mono()) }, s.fg)
                })
                .collect();
            // The shell's cursor: the cell at its column, painted into the text (fallback glyphs
            // such as ❯ or file icons are wider than a cell, so a box on the grid would drift).
            let mut cell = None;
            if let Some((_, col)) = cursor.filter(|c| c.0 == l) {
                let (mut cells, mut at) = (0, text.len());
                for (i, ch) in text.char_indices() {
                    if cells >= col {
                        at = i;
                        break;
                    }
                    cells += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
                }
                if cells < col || at == text.len() {
                    // Past the end of the line: pad out to the cursor and put a blank cell there.
                    let pad = col.saturating_sub(cells) + 1;
                    text.push_str(&" ".repeat(pad));
                    runs.push(plain_run(pad, font(mono()), p().ink));
                    at = text.len() - 1;
                }
                cell = Some(at..next_char(&text, at));
            }
            if !text.is_empty() {
                row = row.child(if has_text {
                    self.text_el(a, text, runs, if focused { cell } else { None })
                } else {
                    StyledText::new(text).with_runs(mark_runs(runs, None, if focused { cell } else { None }))
                });
            }
            body = body.child(if has_text { self.anchored(a, row) } else { row.into_any_element() });
        }
        if hi < n {
            body = body.child(div().flex_none().h(zp((n - hi) as f32 * TERM_LH)));
        }
        div()
            .rounded(zp(8.0))
            .border_1()
            .border_color(rgb(if focused { p().accent } else { p().rule }))
            .bg(rgb(p().term_bg))
            .flex()
            .flex_col()
            .child(header)
            .child(body)
            .into_any_element()
    }

    fn render_block(&self, i: usize, block: &Block) -> AnyElement {
        match block {
            Block::Space { height } => div().h(zp(*height)).into_any_element(),
            Block::Terminal { id, lines } => self.render_terminal(i, *id, lines),
            Block::User { text, attachment, quote, .. } => {
                let mut body = div().flex_1().min_w_0().flex().flex_col();
                if let Some(q) = quote {
                    body = body.child(
                        div()
                            .mb(zp(4.0))
                            .pl(zp(10.0))
                            .border_l_2()
                            .border_color(rgb(p().accent))
                            .text_size(zp(13.5))
                            .line_height(zp(20.0))
                            .text_color(rgb(p().muted))
                            .line_clamp(3)
                            .child(q.clone()),
                    );
                }
                if !text.trim().is_empty() {
                    for (l, line) in text.split('\n').enumerate() {
                        let a = Anchor { block: i, part: 0, item: l };
                        let row = div().min_h(zp(24.0)).text_size(zp(15.0)).line_height(zp(24.0)).text_color(rgb(p().ink2));
                        body = body.child(if line.trim().is_empty() {
                            row.into_any_element()
                        } else {
                            let runs = tag_runs(line, &font(sans()), p().ink2);
                            self.anchored(a, row.child(self.text_el(a, line.to_owned(), runs, None)))
                        });
                    }
                }
                if let Some(a) = attachment {
                    body = body.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(zp(6.0))
                            .mt(zp(2.0))
                            .text_size(zp(12.0))
                            .text_color(rgb(p().muted))
                            .child(div().size(zp(6.0)).rounded_full().bg(rgb(p().user)))
                            .child(if a.is_empty() {
                                div().italic().text_color(rgb(p().faint)).child("reading your ink…")
                            } else {
                                div().child(a.clone())
                            }),
                    );
                }
                div()
                    .flex()
                    .gap(zp(12.0))
                    .items_start()
                    .child(Self::you().w(zp(EDITOR_GUTTER - 12.0)))
                    .child(body)
                    .into_any_element()
            }
            Block::Agent { parts, done, error } => {
                let last = i + 1 == self.nb.blocks.len();
                let streaming = last && !done && self.agent_busy;
                let mut content = div().flex_1().min_w_0().flex().flex_col().gap(zp(10.0));
                if streaming && parts.is_empty() {
                    content = content.child(
                        div()
                            .h(zp(24.0))
                            .flex()
                            .items_center()
                            .font_family(serif())
                            .italic()
                            .text_size(zp(14.0))
                            .text_color(rgb(p().muted))
                            .child("thinking…")
                            .with_animation(
                                ("thinking", i),
                                Animation::new(Duration::from_millis(1100)).repeat().with_easing(pulsating_between(0.3, 1.0)),
                                |el, t| el.opacity(t),
                            ),
                    );
                }

                let n_parts = parts.len();
                for (pi, part) in parts.iter().enumerate() {
                    match part {
                        Part::Text(t) => {
                            let blocks = self.md(t);
                            let mut prose = div().flex().flex_col().gap(zp(10.0));
                            for (j, b) in blocks.iter().enumerate() {
                                let a = Anchor { block: i, part: pi, item: j };
                                let el = self.md_text(a, b).unwrap_or_else(|| md_blocks(std::slice::from_ref(b), 0).pop().unwrap());
                                prose = prose.child(self.anchored(a, el));
                            }
                            if streaming && pi + 1 == n_parts && self.msg_open {
                                prose = prose.child(div().text_color(rgb(p().accent)).child("▍"));
                            }
                            content = content.child(prose);
                        }
                        Part::Space { .. } if in_tool_run(parts, pi) => {}
                        Part::Space { height } => {
                            content = content.child(div().h(zp(*height - 10.0).max(zp(0.0))));
                        }
                        Part::Tool { .. } => {
                            // A run of tool calls is one drum: render it at its first call.
                            if parts[..pi].iter().rev().find(|p| !thin_space(p)).is_some_and(|p| matches!(p, Part::Tool { .. })) {
                                continue;
                            }
                            let span = parts[pi..].iter().take_while(|p| thin_space(p) || matches!(p, Part::Tool { .. })).count();
                            let run: Vec<(&str, &str)> = parts[pi..pi + span]
                                .iter()
                                .filter_map(|p| if let Part::Tool { name, summary } = p { Some((name.as_str(), summary.as_str())) } else { None })
                                .collect();
                            let live = streaming && pi + span == n_parts;
                            content = content.child(self.tool_run(i, pi, &run, live));
                        }
                        Part::Sketch { strokes, labels, height } => {
                            // Drawn SKETCH_W wide: shrunk with the column when it is narrower.
                            let z = self.zoom * (col_w() / SKETCH_W).min(1.0);
                            let mut drawn: Vec<Stroke> = strokes.clone();
                            if let Some(a) = self.anims.front() {
                                if matches!(a.target, Target::Sketch(b, p) if b == i && p == pi) {
                                    drawn.push(Stroke {
                                        samples: a.stroke.samples[..a.shown.min(a.stroke.samples.len())].to_vec(),
                                        ..a.stroke.clone()
                                    });
                                }
                            }
                            content = content.child(self.anchored(
                                Anchor { block: i, part: pi, item: 0 },
                                div()
                                    .relative()
                                    .w(px(SKETCH_W * z))
                                    .h(px(*height * z))
                                    .child(
                                        canvas(
                                            |_, _, _| {},
                                            move |b, _, window, _| {
                                                let refs: Vec<&Stroke> = drawn.iter().collect();
                                                paint_strokes(window, &refs, f32::from(b.origin.x), f32::from(b.origin.y), z, None);
                                            },
                                        )
                                        .absolute()
                                        .size_full(),
                                    )
                                    .children(labels.iter().map(|n| note_el(n, n.x * z, n.y * z))),
                            ));
                        }
                    }
                }
                if let Some(e) = error.as_ref().filter(|_| *done || !self.agent_busy) {
                    content = content.child(div().text_size(zp(13.0)).text_color(rgb(p().error)).child(e.clone()));
                }
                div()
                    .flex()
                    .gap(zp(12.0))
                    .items_start()
                    .child(div().w(zp(EDITOR_GUTTER - 12.0)).flex_none())
                    .child(content)
                    .into_any_element()
            }
            Block::Figure { prompt, from, image, width, height, open } => {
                let measured = self.measured.clone();
                let mut card = div()
                    .relative()
                    .flex()
                    .flex_col()
                    .gap(zp(12.0))
                    .p(zp(18.0))
                    .rounded(zp(12.0))
                    .bg(rgb(p().surface))
                    .border_1()
                    .border_color(rgb(p().rule))
                    .child(
                        div()
                            .font_family(mono())
                            .text_size(zp(11.0))
                            .text_color(rgb(p().accent))
                            .child(format!("{} ASKS", from.to_uppercase())),
                    )
                    .child(div().font_family(serif()).text_size(zp(21.0)).line_height(zp(27.0)).child(prompt.clone()));
                if let Some(path) = image {
                    let max_w = col_w() - 38.0;
                    let k = (max_w / *width as f32).min(1.6);
                    let (iw, ih) = (*width as f32 * k, *height as f32 * k);
                    let m = measured.clone();
                    let (scroll, z, half_w) = (self.scroll, self.zoom, self.viewport.0 / 2.0);
                    card = card.child(
                        div()
                            .relative()
                            .w(zp(iw))
                            .h(zp(ih))
                            .rounded(zp(6.0))
                            .overflow_hidden()
                            .child(img(path.clone()).size_full())
                            .child(probe(move |b| {
                                let r = screen_rect(b);
                                m.borrow_mut().figures.insert(i, Rect::new((r.x - half_w) / z, r.y / z + scroll, r.w / z, r.h / z));
                            })),
                    );
                }
                if *open {
                    let button = |label: &'static str, action: Action, dark: bool| {
                        let m = measured.clone();
                        div()
                            .relative()
                            .px(zp(14.0))
                            .py(zp(6.0))
                            .rounded(zp(6.0))
                            .text_size(zp(13.0))
                            .when(dark, |d| d.bg(rgb(p().ink)).text_color(rgb(p().paper)))
                            .when(!dark, |d| d.border_1().border_color(rgb(p().rule_strong)).text_color(rgb(p().ink2)))
                            .child(label)
                            .child(probe(move |b| m.borrow_mut().hits.push((screen_rect(b), action))))
                    };
                    card = card.child(
                        div()
                            .flex()
                            .justify_end()
                            .gap_2()
                            .child(button("Skip", Action::Skip, false))
                            .child(button("Send", Action::Send, true)),
                    );
                } else {
                    card = card.child(div().text_size(zp(12.0)).text_color(rgb(p().muted)).child("Sent"));
                }
                self.anchored(Anchor { block: i, part: 0, item: 0 }, card)
            }
        }
    }

    /// The composer: just the next row of the thread, free text, edited with vim.
    /// The `:config` card: theme, the three typefaces and text size; or, picking
    /// a typeface, a filtered list of every family on the machine.
    fn render_side(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let side = self.side.as_ref()?;
        let (card, close) = self.side_layout()?;
        let focused = side.focused;
        let mono_small = |color: u32| div().font_family(mono()).text_size(px(11.0)).text_color(rgb(color));
        let switch = self.side_switch();
        let book = self.book.as_ref().zip(self.book_view());
        let (head, body, foot) = match (self.code.as_ref(), self.code_geom()) {
            _ if book.is_some() => {
                let (b, view) = book.unwrap();
                let page = b.page(view);
                let controls: f32 = self.book_buttons().iter().map(|(r, ..)| r.w + 2.0).sum::<f32>() + 8.0;
                let head = div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .min_w_0()
                    .pr(px(40.0 + controls + switch.as_ref().map_or(0.0, |(r, ..)| r.w + 6.0)))
                    .child(div().min_w_0().truncate().font_family(serif()).text_size(px(13.5)).text_color(rgb(p().ink)).child(b.title.clone()));
                let left = match &side.command {
                    Some(cmd) => div()
                        .flex()
                        .items_center()
                        .min_w_0()
                        .gap(px(10.0))
                        .child(mono_small(p().ink).flex_none().child(format!(":{cmd}▏")))
                        .when_some(completions(side.completion.as_ref()), |d, c| d.child(c)),
                    None if focused => mono_small(p().faint).child("j/k scroll · n/p page · :N go to · pen highlights"),
                    None => mono_small(p().faint).child("alt+] focus · pen highlights"),
                };
                let foot = div()
                    .flex()
                    .w_full()
                    .items_center()
                    .child(left)
                    .child(div().flex_1())
                    .child(mono_small(p().muted).child(format!("{} / {}", page + 1, b.pages())));
                (head.into_any_element(), self.render_book(b, view, cx), foot.into_any_element())
            }
            (Some(doc), Some(g)) => {
                let e = &doc.editor;
                let dir = doc.path.parent().map(|d| {
                    let d = d.display().to_string();
                    let home = std::env::var("HOME").unwrap_or_default();
                    if !home.is_empty() && d.starts_with(&home) { format!("~{}", &d[home.len()..]) } else { d }
                });
                let head = div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .min_w_0()
                    .pr(px(40.0 + switch.as_ref().map_or(0.0, |(r, ..)| r.w + 6.0)))
                    .child(div().flex_none().font_family(mono()).text_size(px(12.5)).text_color(rgb(p().ink)).child(doc.name()))
                    .when(doc.dirty(), |d| d.child(div().flex_none().w(px(6.0)).h(px(6.0)).rounded_full().bg(rgb(p().terra))))
                    .child(div().min_w_0().truncate().font_family(mono()).text_size(px(10.5)).text_color(rgb(p().faint)).child(dir.unwrap_or_default()))
                    .child(div().flex_1())
                    .child(div().flex_none().text_size(px(11.0)).text_color(rgb(p().muted)).child(doc.syntax.clone()));
                let left = match e.mode {
                    Mode::Command => div()
                        .flex()
                        .items_center()
                        .min_w_0()
                        .gap(px(10.0))
                        .child(mono_small(p().ink).flex_none().child(format!("{}{}▏", e.prompt, e.command)))
                        .when_some(completions(e.completion.as_ref()), |d, c| d.child(c)),
                    mode => mono_small(if mode == Mode::Insert { p().terra } else { p().muted }).child(format!("{}  {}", mode.label(), e.pending_keys())),
                };
                let foot = div()
                    .flex()
                    .w_full()
                    .items_center()
                    .child(left)
                    .child(div().flex_1())
                    .child(mono_small(p().faint).child(format!(
                        "Ln {}, Col {}   {}",
                        e.row + 1,
                        e.col + 1,
                        if focused { "ctrl+l ask about this · alt+[ notebook" } else { "alt+] edit" }
                    )));
                (head.into_any_element(), self.render_code(doc, g, focused, cx), foot.into_any_element())
            }
            _ => {
                let foot = match &side.command {
                    Some(cmd) => div()
                        .flex()
                        .items_center()
                        .min_w_0()
                        .gap(px(10.0))
                        .child(mono_small(p().ink).flex_none().child(format!(":{cmd}▏")))
                        .when_some(completions(side.completion.as_ref()), |d, c| d.child(c)),
                    None if focused => mono_small(p().faint).child(":q close · alt+[ notebook"),
                    None => mono_small(p().faint).child("alt+] focus"),
                };
                let head = div().font_family(mono()).text_size(px(10.5)).text_color(rgb(p().muted));
                match self.nb.skills.as_ref() {
                    Some(map) => (head.child("PROGRESS").into_any_element(), self.render_progress(map), foot.into_any_element()),
                    None => {
                        let body = div()
                            .flex_1()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(13.0))
                            .text_color(rgb(p().faint))
                            .child("Nothing here yet");
                        (head.child("SIDE").into_any_element(), body.into_any_element(), foot.into_any_element())
                    }
                }
            }
        };
        let el = abs(card)
            .occlude()
            .opacity(side.shown())
            .flex()
            .flex_col()
            .rounded(px(16.0))
            .bg(rgb(p().tray))
            .border_1()
            .border_color(rgb(if focused { p().rule_strong } else { p().card_border }))
            .shadow_lg()
            .overflow_hidden()
            .font_family(sans())
            .text_color(rgb(p().ink))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.focus.focus(window);
                    this.focus_side(true);
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            // The pointer has left the notebook: nothing there is hovered any more (the rail's tooltip).
            .on_mouse_move(cx.listener(|this, _, _, cx| {
                if this.mouse.take().is_some() {
                    cx.notify();
                }
            }))
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .h(px(SIDE_HEAD))
                    .flex_none()
                    .px(px(16.0))
                    .flex()
                    .items_center()
                    .gap(px(9.0))
                    .child(div().flex_none().w(px(6.0)).h(px(6.0)).rounded_full().bg(rgb(if focused { p().terra } else { p().faint })))
                    .child(div().flex_1().min_w_0().child(head)),
            )
            .child(body)
            .child(
                div()
                    .h(px(STATUS_H))
                    .flex_none()
                    .px(px(16.0))
                    .flex()
                    .items_center()
                    .border_t_1()
                    .border_color(rgb(p().rule))
                    .child(foot),
            )
            .child(
                abs(close.relative_to(card))
                    .id("side-close")
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(8.0))
                    .text_size(px(16.0))
                    .text_color(rgb(p().muted))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(p().sunken)))
                    .child("×")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.close_side();
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    ),
            )
            .when_some(self.side_grip(), |el, grip| {
                let resizing = self.side_resizing;
                let pad = cx.entity().downgrade();
                el.child(
                    abs(grip.relative_to(card))
                        .id("side-grip")
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor(CursorStyle::ResizeLeftRight)
                        .group("grip")
                        .child(
                            div()
                                .w(px(4.0))
                                .h(px(44.0))
                                .rounded_full()
                                .bg(rgb(if resizing { p().terra } else { p().rule_strong }))
                                .opacity(if resizing { 1.0 } else { 0.55 })
                                .group_hover("grip", |s| s.opacity(1.0)),
                        )
                        // While dragging, follow the mouse anywhere in the window (it soon leaves the grip).
                        .child(
                            canvas(
                                |_, _, _| {},
                                move |_, _, window, _| {
                                    if !resizing {
                                        return;
                                    }
                                    let moved = pad.clone();
                                    window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _, cx| {
                                        if phase == gpui::DispatchPhase::Bubble {
                                            let _ = moved.update(cx, |this, cx| {
                                                this.resize_side(f32::from(ev.position.x));
                                                cx.notify();
                                            });
                                        }
                                    });
                                    let up = pad.clone();
                                    window.on_mouse_event(move |_: &gpui::MouseUpEvent, phase, _, cx| {
                                        if phase == gpui::DispatchPhase::Bubble {
                                            let _ = up.update(cx, |this, cx| {
                                                this.end_resize();
                                                cx.notify();
                                            });
                                        }
                                    });
                                },
                            )
                            .absolute()
                            .size_full(),
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                if !this.pen_in_range {
                                    this.side_resizing = true;
                                }
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        ),
                )
            })
            .children(self.book_buttons().into_iter().enumerate().map(|(i, (rect, label, what))| {
                abs(rect.relative_to(card))
                    .id(("book-button", i))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(7.0))
                    .font_family(mono())
                    .text_size(px(if label.chars().count() == 1 { 14.0 } else { 10.5 }))
                    .text_color(rgb(p().muted))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(p().sunken)).text_color(rgb(p().ink)))
                    .child(label)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            if !this.pen_in_range {
                                this.book_button(what);
                            }
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    )
            }))
            .when_some(switch, |el, (rect, label, face)| {
                el.child(
                    abs(rect.relative_to(card))
                        .id("side-switch")
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(7.0))
                        .font_family(mono())
                        .text_size(px(10.5))
                        .text_color(rgb(p().muted))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(p().sunken)).text_color(rgb(p().ink)))
                        .child(label)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.turn_side(face);
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        ),
                )
            });
        Some(el.into_any_element())
    }

    /// The book's pages, the human's highlights, the agent's marks and notes. The pen comes in raw
    /// (on_input); the mouse highlights by dragging, and the wheel scrolls.
    fn render_book(&self, b: &book::Reader, view: book::View, cx: &mut Context<Self>) -> AnyElement {
        let scene = b.scene(view);
        let (edge, hl, mark) = (p().rule_strong, 0xf2c230, p().terra);
        let origin = (view.body.x, view.body.y);
        let notes = b.notes(view).into_iter().map(|n| {
            div()
                .absolute()
                .left(px(n.x - origin.0))
                .top(px(n.y - origin.1))
                .max_w(px(n.w))
                .opacity(n.alpha)
                .px(px(8.0))
                .py(px(3.0))
                .rounded(px(6.0))
                .bg(tint(p().tray, 0xee))
                .border_1()
                .border_color(tint(p().terra, 0x66))
                .font_family(serif())
                .italic()
                .text_size(px(14.0))
                .line_height(px(18.0))
                .text_color(rgb(p().terra))
                .child(n.text)
        });
        let editing = self.book_note.as_ref().map(|(id, _)| *id);
        let hl_notes = b.highlight_notes(view, editing).into_iter().map(|n| {
            div()
                .absolute()
                .left(px(n.x - origin.0))
                .top(px(n.y - origin.1))
                .max_w(px(n.w))
                .px(px(8.0))
                .py(px(3.0))
                .rounded(px(6.0))
                .bg(tint(p().tray, 0xee))
                .border_1()
                .border_color(tint(hl, 0x99))
                .text_size(px(13.0))
                .line_height(px(18.0))
                .text_color(rgb(p().ink_dark))
                .child(n.text)
        });
        let menu = (!self.book_menu_items().is_empty()).then(|| {
            let items = self.book_menu_items();
            let top = items[0].0;
            div()
                .absolute()
                .left(px(top.x - 4.0 - origin.0))
                .top(px(top.y - 4.0 - origin.1))
                .w(px(top.w + 8.0))
                .p(px(4.0))
                .rounded(px(8.0))
                .bg(rgb(p().tray))
                .border_1()
                .border_color(rgb(p().card_border))
                .shadow_lg()
                .occlude()
                .children(items.into_iter().map(|(r, label, what)| {
                    let danger = what == 'd';
                    div()
                        .id(SharedString::from(format!("book-menu-{what}")))
                        .h(px(r.h))
                        .px(px(10.0))
                        .flex()
                        .items_center()
                        .justify_between()
                        .rounded(px(5.0))
                        .cursor_pointer()
                        .text_size(px(13.0))
                        .text_color(rgb(if danger { p().error } else { p().ink_dark }))
                        .hover(|s| s.bg(rgb(p().sunken)))
                        .child(label)
                        .child(div().text_size(px(11.0)).text_color(rgb(p().faint)).child(what.to_string()))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                if !this.pen_in_range {
                                    this.book_menu_pick(what);
                                }
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                }))
        });
        let note_box = self.book_note_rect().zip(self.book_note.as_ref()).map(|(r, (_, text))| {
            div()
                .absolute()
                .left(px(r.x - origin.0))
                .top(px(r.y - origin.1))
                .w(px(r.w))
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(8.0))
                .bg(rgb(p().tray))
                .border_1()
                .border_color(tint(hl, 0xcc))
                .shadow_lg()
                .occlude()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(13.0))
                        .line_height(px(18.0))
                        .text_color(rgb(if text.is_empty() { p().faint } else { p().ink_dark }))
                        .child(if text.is_empty() { "Write a note…".to_owned() } else { format!("{text}▏") }),
                )
                .child(div().text_size(px(11.0)).text_color(rgb(p().faint)).child("enter keeps · shift+enter new line · esc cancels"))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        });
        div()
            .id("book")
            .relative()
            .flex_1()
            .overflow_hidden()
            .bg(rgb(p().sunken))
            .cursor(CursorStyle::IBeam)
            .child(canvas(|_, _, _| {}, move |_, _, window, _| book::paint(&scene, window, edge, hl, mark)).absolute().size_full())
            .children(notes)
            .children(hl_notes)
            .children(note_box)
            .children(menu)
            .on_scroll_wheel(cx.listener(|this, ev: &ScrollWheelEvent, _, cx| {
                let d = ev.delta.pixel_delta(px(40.0));
                let (dx, dy) = (f32::from(d.x), f32::from(d.y));
                let (dx, dy) = if ev.modifiers.shift { (dy, 0.0) } else { (dx, dy) };
                if let (Some(view), Some(b)) = (this.book_view(), this.book.as_mut()) {
                    if ev.modifiers.control {
                        let z = b.zoom();
                        b.set_zoom(z + dy.signum() * 0.1);
                    } else {
                        b.scroll_by(view, -dy);
                        b.pan_by(view, -dx);
                    }
                }
                cx.stop_propagation();
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    this.focus.focus(window);
                    this.book_right_click(f32::from(ev.position.x), f32::from(ev.position.y));
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    this.focus.focus(window);
                    // The pen is read raw: a pointer the compositor makes from it would draw twice.
                    if this.pen_in_range {
                        return;
                    }
                    let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                    this.book_pen_event(x, y, true, false);
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if !this.pen_in_range && ev.pressed_button == Some(MouseButton::Left) && this.book.as_ref().is_some_and(|b| b.inking()) && !this.book_swallow {
                    let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                    this.book_pen_event(x, y, true, false);
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &gpui::MouseUpEvent, _, cx| {
                    if this.pen_in_range {
                        return;
                    }
                    let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                    this.book_pen_event(x, y, false, false);
                    cx.notify();
                }),
            )
            .into_any_element()
    }

    /// The skill map: each subskill with its level as five steps, the one in focus in terracotta,
    /// and the tutor's note under it.
    fn render_progress(&self, map: &SkillMap) -> AnyElement {
        let s = self.side_scale;
        let mut col = div()
            .id("progress")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .px(px(20.0))
            .pt(px(4.0))
            .pb(px(18.0));
        if !map.topic.is_empty() {
            col = col.child(
                div()
                    .pb(px(8.0 * s))
                    .font_family(serif())
                    .text_size(px(21.0 * s))
                    .line_height(px(27.0 * s))
                    .text_color(rgb(p().ink))
                    .child(map.topic.clone()),
            );
        }
        for (i, skill) in map.skills.iter().enumerate() {
            let lit = if skill.focus { p().terra } else { p().ink2 };
            col = col.child(
                div()
                    .flex_none()
                    .py(px(11.0 * s))
                    .when(i > 0, |d| d.border_t_1().border_color(rgb(p().rule)))
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(14.5 * s))
                                    .line_height(px(19.0 * s))
                                    .text_color(rgb(if skill.focus { p().ink } else { p().ink2 }))
                                    .when(skill.focus, |d| d.font_weight(FontWeight::MEDIUM))
                                    .child(skill.name.clone()),
                            )
                            .child(div().flex_none().font_family(mono()).text_size(px(10.5 * s)).text_color(rgb(p().muted)).child(format!("{}/5", skill.level))),
                    )
                    .child(div().flex().gap(px(3.0)).mt(px(7.0 * s)).children(
                        (0..5u8).map(|k| div().flex_1().h(px(3.0)).rounded(px(2.0)).bg(rgb(if k < skill.level { lit } else { p().rule_strong }))),
                    ))
                    .when(!skill.note.is_empty(), |d| {
                        d.child(
                            div()
                                .mt(px(7.0 * s))
                                .text_size(px(12.5 * s))
                                .line_height(px(17.0 * s))
                                .italic()
                                .text_color(rgb(p().muted))
                                .child(skill.note.clone()),
                        )
                    }),
            );
        }
        col.into_any_element()
    }

    /// The send button, bottom right: tap sends; hold to dictate; while recording, a tap stops.
    fn render_send_button(&self, w: f32, h: f32) -> AnyElement {
        const SIZE: f32 = ui::FAB;
        let m = self.measured.clone();
        let ready = !self.editor.is_empty() || !self.ink_changes().is_empty();
        let (bg, label): (u32, Option<String>) = match self.voice {
            Voice::Recording(since) => {
                let s = since.elapsed().as_secs();
                let (marks, notes) = self.dictation.as_ref().map_or((0, 0), |d| (d.marks.len(), d.notes()));
                let mut label = format!("{}:{:02}", s / 60, s % 60);
                if marks > 0 {
                    label.push_str(&format!(" · {marks} mark{}", if marks == 1 { "" } else { "s" }));
                }
                if notes > 0 {
                    label.push_str(&format!(" · {notes} note{}", if notes == 1 { "" } else { "s" }));
                }
                (0xd33f3f, Some(label))
            }
            Voice::Transcribing => (p().muted, Some("transcribing…".to_owned())),
            Voice::Idle => (p().fab, None),
        };
        let held = self.send_press.is_some() && !self.send_long;
        let icon: AnyElement = match self.voice {
            Voice::Recording(_) => div()
                .w(px(14.0))
                .h(px(14.0))
                .rounded(px(3.0))
                .bg(rgb(0xffffff))
                .with_animation("rec", Animation::new(Duration::from_millis(1200)).repeat().with_easing(pulsating_between(0.45, 1.0)), |el, t| el.opacity(t))
                .into_any_element(),
            Voice::Transcribing => div()
                .text_size(px(18.0))
                .text_color(rgb(p().paper))
                .child("…")
                .with_animation("tx", Animation::new(Duration::from_millis(900)).repeat().with_easing(pulsating_between(0.3, 1.0)), |el, t| el.opacity(t))
                .into_any_element(),
            Voice::Idle => canvas(
                |_, _, _| {},
                |b, _, window, _| ui::paint_send(window, b),
            )
            .size_full()
            .opacity(if ready { 1.0 } else { 0.76 })
            .into_any_element(),
        };
        let (cx_, cy) = self.send_center();
        let _ = h;
        // The recording's label sits on the side of the button with more room.
        let label_left = cx_ > w / 2.0;
        let mut el = div()
            .absolute()
            .top(px(cy - SIZE / 2.0))
            .h(px(SIZE))
            .flex()
            .items_center()
            .gap(px(10.0));
        // (the parent is the whole window, wider than the notebook when the side panel is out: placed from the left)
        el = if label_left {
            el.left(px(0.0)).w(px(cx_ + SIZE / 2.0)).justify_end().flex_row()
        } else {
            el.left(px(cx_ - SIZE / 2.0)).flex_row_reverse().justify_end()
        };
        if let Some(label) = label {
            el = el.child(
                div()
                    .px(px(10.0))
                    .py(px(4.0))
                    .rounded_full()
                    .bg(tint(p().tray, 0xee))
                    .font_family(mono())
                    .text_size(px(12.0))
                    .text_color(rgb(p().ink2))
                    .child(label),
            );
        }
        el.child(
            div()
                .id("send-button")
                .relative()
                .w(px(SIZE))
                .h(px(SIZE))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgb(bg))
                .shadow_lg()
                .cursor_pointer()
                .when(held, |d| d.opacity(0.8))
                .child(icon)
                // Pen, finger and mouse all land here through the hit list.
                .child(probe(move |b| m.borrow_mut().hits.push((screen_rect(b), Action::SendButton)))),
        )
        .into_any_element()
    }

    fn render_notebooks_button(&self) -> AnyElement {
        let m = self.measured.clone();
        let line = || div().w(px(14.0)).h(px(1.6)).rounded(px(1.0)).bg(rgb(p().muted));
        abs(NOTEBOOKS_BUTTON)
            .id("notebooks-button")
            .rounded(px(10.0))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(3.5))
            .cursor_pointer()
            .when(self.notebooks.is_some(), |d| d.bg(rgb(p().sunken)))
            .hover(|s| s.bg(rgb(p().sunken)))
            .child(line())
            .child(line())
            .child(line())
            // A tap (pen, finger or mouse) lands here through the hit list.
            .child(probe(move |b| m.borrow_mut().hits.push((screen_rect(b), Action::Notebooks))))
            .into_any_element()
    }

    /// The notebooks, on the left: a new one, the open one, and the ones put away.
    fn render_notebooks(&self, h: f32, cx: &mut Context<Self>) -> AnyElement {
        let Some(list) = self.notebooks.as_ref() else { return div().into_any_element() };
        let mut rows: Vec<(usize, String, String, Option<&'static str>)> = vec![
            (0, "New notebook".into(), "start fresh, with a new conversation".into(), None),
        ];
        for (i, e) in list.entries.iter().enumerate() {
            rows.push((i + 1, e.title.clone(), format!("{} message(s) · {}", e.messages, ago(e.modified)), e.open.then_some("open")));
        }
        const ROW_H: f32 = 58.0;
        let fits = (((h - 120.0) / ROW_H).floor() as usize).max(3);
        let start = list.sel.saturating_sub(fits / 2).min(rows.len().saturating_sub(fits));
        let mut items = div().flex().flex_col().gap(px(2.0)).px(px(8.0));
        // A small target inside a row, answering through the hit list (pen, finger and mouse alike).
        let button = |label: &'static str, action: Action, strong: bool| {
            let m = self.measured.clone();
            div()
                .relative()
                .flex_none()
                .px(px(10.0))
                .py(px(4.0))
                .rounded(px(7.0))
                .text_size(px(12.0))
                .when(strong, |d| d.bg(rgb(p().terra)).text_color(rgb(p().paper)))
                .when(!strong, |d| d.border_1().border_color(rgb(p().rule_strong)).text_color(rgb(p().ink2)))
                .child(label)
                .child(probe(move |b| m.borrow_mut().hits.push((screen_rect(b), action))))
        };
        for (row, title, sub, tag) in rows.into_iter().skip(start).take(fits) {
            let picked = row == list.sel;
            let asking = list.confirm == Some(row);
            let m = self.measured.clone();
            let close = (row >= 1 && !asking).then(|| {
                let m = self.measured.clone();
                div()
                    .relative()
                    .flex_none()
                    .w(px(26.0))
                    .h(px(26.0))
                    .rounded(px(8.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(15.0))
                    .text_color(rgb(if picked { p().muted } else { p().faint }))
                    .child("×")
                    .child(probe(move |b| m.borrow_mut().hits.push((screen_rect(b), Action::DeleteNotebook(row)))))
            });
            let sub_el = if asking {
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(div().text_size(px(12.0)).text_color(rgb(p().terra)).child("Delete this notebook?"))
                    .child(button("Delete  y", Action::ConfirmDelete(true), true))
                    .child(button("Keep  n", Action::ConfirmDelete(false), false))
                    .into_any_element()
            } else {
                div().truncate().text_size(px(11.5)).text_color(rgb(p().muted)).child(sub).into_any_element()
            };
            items = items.child(
                div()
                    .relative()
                    .h(px(ROW_H - 2.0))
                    .px(px(12.0))
                    .rounded(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .when(picked, |d| d.bg(rgb(p().sunken)))
                    .child(div().flex_none().w(px(3.0)).h(px(22.0)).rounded(px(1.5)).when(picked, |d| d.bg(rgb(p().accent))))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(14.0))
                                    .text_color(rgb(if row == 0 { p().terra } else { p().ink }))
                                    .child(if row == 0 { format!("+  {title}") } else { title }),
                            )
                            .child(sub_el),
                    )
                    .when(asking, |d| d.bg(tint(p().terra, 0x14)))
                    .when_some(tag.filter(|_| !asking), |d, t| d.child(div().flex_none().text_size(px(10.5)).font_family(mono()).text_color(rgb(p().faint)).child(t)))
                    .children(close)
                    .child(probe(move |b| m.borrow_mut().hits.push((screen_rect(b), Action::OpenNotebook(row))))),
            );
        }
        let card = div()
            .absolute()
            .left(px(10.0))
            .top(px(10.0))
            .w(px(NOTEBOOKS_W))
            .h(px(h - 20.0))
            .rounded(px(16.0))
            .bg(rgb(p().tray))
            .border_1()
            .border_color(rgb(p().card_border))
            .shadow_lg()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(SIDE_HEAD))
                    .flex_none()
                    .pl(px(56.0))
                    .flex()
                    .items_center()
                    .font_family(mono())
                    .text_size(px(10.5))
                    .text_color(rgb(p().muted))
                    .child("NOTEBOOKS"),
            )
            .child(div().flex_1().min_h_0().pt(px(4.0)).child(items))
            .child(
                div()
                    .h(px(STATUS_H))
                    .flex_none()
                    .px(px(16.0))
                    .flex()
                    .items_center()
                    .border_t_1()
                    .border_color(rgb(p().rule))
                    .font_family(mono())
                    .text_size(px(11.0))
                    .text_color(rgb(p().faint))
                    .child(if list.confirm.is_some() { "y delete · n keep" } else { "j/k move · ⏎ open · n new · x delete · esc close" }),
            );
        // A click outside the list closes it; inside, rows answer through the hit list.
        div()
            .absolute()
            .left(px(0.0))
            .top(px(0.0))
            .size_full()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    if f32::from(ev.position.x) > NOTEBOOKS_W + 10.0 && this.hit(f32::from(ev.position.x), f32::from(ev.position.y)).is_none() {
                        this.notebooks = None;
                        cx.stop_propagation();
                        cx.notify();
                    }
                }),
            )
            .child(card)
            .child(self.render_notebooks_button())
            .into_any_element()
    }

    /// One tool call: what was done, and on what (one line, cut with an ellipsis).
    fn tool_row(name: &str, summary: &str) -> gpui::Div {
        let verb = tool_verb(name);
        // Mono: 0.6 em per char, after a verb up to "Edited" wide.
        let fits = ((col_w() - EDITOR_GUTTER - 110.0) / (12.5 * 0.6)) as usize;
        let line = summary.split_whitespace().collect::<Vec<_>>().join(" ");
        let line = if line.chars().count() > fits { format!("{}…", line.chars().take(fits.saturating_sub(1)).collect::<String>()) } else { line };
        div()
            .flex()
            .items_center()
            .min_w_0()
            .h(zp(TOOL_ROW))
            .gap(zp(8.0))
            .text_size(zp(13.0))
            .child(div().flex_none().text_color(rgb(p().ink2)).child(verb.to_owned()))
            .child(div().flex_1().min_w_0().truncate().font_family(mono()).text_size(zp(12.5)).text_color(rgb(p().muted)).child(line))
    }
}

/// A gap a reply left for handwriting that isn't there (16 px, from before gaps needed ink): it doesn't
/// break a run of tool calls.
fn thin_space(p: &Part) -> bool {
    matches!(p, Part::Space { height } if *height <= BLOCK_GAP - 10.0 + 0.5)
}

/// Whether part `i` (a thin gap) sits between two tool calls of one run.
fn in_tool_run(parts: &[Part], i: usize) -> bool {
    let tool = |p: Option<&Part>| matches!(p, Some(Part::Tool { .. }));
    thin_space(&parts[i]) && tool(parts[..i].iter().rev().find(|p| !thin_space(p))) && tool(parts[i + 1..].iter().find(|p| !thin_space(p)))
}

/// What a tool call did, as a verb ("Ran", "Read").
fn tool_verb(name: &str) -> &str {
    match name {
            "bash" => "Ran",
            "read" | "browser_read" => "Read",
            "browser_search" => "Searched",
            "browser_open" | "code_open" => "Opened",
            "browser_snapshot" => "Looked at tab",
            "browser_act" => "Browser",
            "browser_show" => "Showed you tab",
            "browser_close" => "Closed tab",
            "write" => "Wrote",
            "edit" => "Edited",
            "skill" => "Using skill",
            "code_read" => "Read code",
            "book_open" => "Opened book",
            "book_status" => "Checked the book",
            "book_highlights" => "Read your highlights",
            "book_read" => "Read pages",
            "book_look" => "Looked at page",
            "book_mark" => "Marked",
            "book_goto" => "Turned to",
            "book_highlight" => "Highlighted",
            "book_unhighlight" => "Removed highlight",
            "book_note" => "Wrote a note",
            "book_undo" => "Undid in the book",
            "book_redo" => "Redid in the book",
            "book_view" => "Changed the book's view",
            "code_edit" => "Edited code",
            other => other,
    }
}

/// A finished run of tool calls in one line: "Edited code, ran 2 commands, read 3 files".
fn tool_summary(names: &[&str]) -> String {
    // What each call did, as (verb, (noun, nouns)): calls that did the same thing count together.
    let kind = |name: &str| -> (String, Option<(&'static str, &'static str)>) {
        let noun = match name {
            "bash" => Some(("command", "commands")),
            "read" | "code_read" | "write" | "edit" => Some(("file", "files")),
            "browser_read" | "browser_open" => Some(("page", "pages")),
            "browser_search" => Some(("search", "searches")),
            _ => None,
        };
        let verb = tool_verb(name).to_lowercase();
        let verb = if noun.is_some() { verb.trim_end_matches(" code").to_owned() } else { verb };
        (verb, noun)
    };
    let mut counts: Vec<((String, Option<(&str, &str)>), usize)> = Vec::new();
    for name in names {
        let k = kind(name);
        match counts.iter_mut().find(|(c, _)| *c == k) {
            Some((_, n)) => *n += 1,
            None => counts.push((k, 1)),
        }
    }
    let text = counts
        .iter()
        .map(|((verb, noun), n)| match noun {
            Some((one, many)) => format!("{verb} {n} {}", if *n == 1 { one } else { many }),
            None if *n == 1 => verb.clone(),
            None => format!("{verb} ×{n}"),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut chars = text.chars();
    chars.next().map(|c| c.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default()
}

impl Pad {

    /// A reply's run of tool calls as a drum one line tall. While the agent works, each new call rolls
    /// in from below as the last rolls away; afterwards the last call shows, and a tap rolls the whole
    /// run down (and back up).
    fn tool_run(&self, block: usize, part: usize, run: &[(&str, &str)], live: bool) -> AnyElement {
        const ROLL: Duration = Duration::from_millis(280);
        let n = run.len();
        let key = (block, part);
        let row = |k: usize| Self::tool_row(run[k].0, run[k].1);
        let ease = |t: f32| 1.0 - (1.0 - t).powi(3);
        if live {
            // The newest call rolls in; the one before it rolls up and away.
            let mut drum = div().relative().h(zp(TOOL_ROW)).overflow_hidden();
            if n > 1 {
                drum = drum.child(
                    div().absolute().left(px(0.0)).right(px(0.0)).top(px(0.0)).child(row(n - 2)).with_animation(
                        SharedString::from(format!("tool-out-{block}-{part}-{n}")),
                        Animation::new(ROLL),
                        move |el, t| {
                            let t = ease(t);
                            el.top(zp(-TOOL_ROW * t)).opacity((1.0 - t) * 0.9)
                        },
                    ),
                );
            }
            drum = drum.child(
                div().absolute().left(px(0.0)).right(px(0.0)).top(px(0.0)).child(row(n - 1)).with_animation(
                    SharedString::from(format!("tool-in-{block}-{part}-{n}")),
                    Animation::new(ROLL),
                    move |el, t| {
                        let t = ease(t);
                        el.top(zp(TOOL_ROW * (1.0 - t))).opacity(0.25 + 0.75 * t)
                    },
                ),
            );
            return drum.into_any_element();
        }
        // Done: the last call, and the rest rolled up above it; a tap turns the drum.
        let open = self.tools_open.contains(&key);
        let turning = self.tools_turned.get(&key).map(|t| t.elapsed()).filter(|e| *e < ROLL);
        let (from, to) = if open { (1.0, n as f32) } else { (n as f32, 1.0) };
        let m = self.measured.clone();
        let mut list = div().absolute().left(px(0.0)).right(px(0.0)).flex().flex_col();
        for k in 0..n {
            list = list.child(row(k));
        }
        // Rows sit at the bottom of the drum, so the last call stays in place as it opens and shuts.
        let drum = div().relative().flex_1().min_w_0().overflow_hidden();
        let drum = match turning {
            Some(_) if n > 1 => drum
                .child(list.with_animation(SharedString::from(format!("tools-list-{block}-{part}-{open}")), Animation::new(ROLL), move |el, t| {
                    let rows = from + (to - from) * ease(t);
                    el.top(zp(TOOL_ROW * (rows - n as f32)))
                }))
                .with_animation(SharedString::from(format!("tools-drum-{block}-{part}-{open}")), Animation::new(ROLL), move |el, t| {
                    el.h(zp(TOOL_ROW * (from + (to - from) * ease(t))))
                })
                .into_any_element(),
            // Shut: one line for the whole run, what it did.
            _ if n > 1 && !open => div()
                .flex_1()
                .min_w_0()
                .h(zp(TOOL_ROW))
                .flex()
                .items_center()
                .truncate()
                .text_size(zp(13.0))
                .text_color(rgb(p().ink2))
                .child(tool_summary(&run.iter().map(|r| r.0).collect::<Vec<_>>()))
                .into_any_element(),
            _ => drum.h(zp(TOOL_ROW * to)).child(list.top(zp(TOOL_ROW * (to - n as f32)))).into_any_element(),
        };
        let more = (n > 1).then(|| {
            div()
                .flex_none()
                .h(zp(TOOL_ROW))
                .flex()
                .items_center()
                .gap(zp(4.0))
                .font_family(mono())
                .text_size(zp(11.0))
                .text_color(rgb(p().faint))
                .child(if open { "▾" } else { "▸" })
        });
        div()
            .relative()
            .flex()
            .items_end()
            .gap(zp(10.0))
            .cursor_pointer()
            .child(drum)
            .children(more)
            .when(n > 1, |d| d.child(probe(move |b| m.borrow_mut().hits.push((screen_rect(b), Action::ToggleTools(block, part))))))
            .into_any_element()
    }

    /// The code editor: gutter, highlighted lines, selection, cursor, the agent's edit flashes, and ink.
    fn render_code(&self, doc: &code::Doc, g: CodeGeom, focused: bool, cx: &mut Context<Self>) -> AnyElement {
        let e = &doc.editor;
        let s = g.s;
        let cell = self.code_cell;
        let lh = code::LH * s;
        let n = e.lines.len();
        let first = ((doc.scroll / code::LH).floor().max(0.0) as usize).min(n);
        let last = (((doc.scroll + g.view_h) / code::LH).ceil() as usize + 1).min(n);
        let tokens = doc.tokens(first, last);
        // Local px in the body of code px / a row.
        let lx = |x: f32| g.gutter + (x - doc.scroll_x) * s;
        let ly = |row: usize| CODE_TOP + (row as f32 * code::LH - doc.scroll) * s;
        let char_x = |row: usize, col: usize| lx(code::PAD + doc.col_x(row, col, cell));
        let base = font(mono());

        let mut body = div()
            .id("code")
            .relative()
            .flex_1()
            .overflow_hidden()
            .bg(rgb(p().paper))
            .font_family(mono())
            .text_size(px(code::FONT * s))
            .line_height(px(lh))
            .cursor(CursorStyle::IBeam);
        // Backgrounds: the cursor's line, the agent's fresh edits, the selection.
        for row in first..last {
            let y = ly(row);
            if row == e.row && focused && e.selection().is_none() {
                body = body.child(div().absolute().left(px(0.0)).top(px(y)).w_full().h(px(lh)).bg(tint(p().ink, 0x0a)));
            }
            if let Some(f) = doc.flash.iter().find(|f| row >= f.0 && row < f.1) {
                let t = f.2.elapsed().as_secs_f32() / 2.2;
                let a = ((1.0 - t).clamp(0.0, 1.0) * 70.0) as u8;
                body = body.child(div().absolute().left(px(0.0)).top(px(y)).w_full().h(px(lh)).bg(tint(p().terra, a)));
            }
        }
        if let Some(((r0, c0), (r1, c1))) = e.selection() {
            let linewise = e.mode == Mode::VisualLine;
            for row in r0.max(first)..=r1.min(last.saturating_sub(1)) {
                let len = e.lines[row].len();
                let a = if row == r0 && !linewise { c0 } else { 0 };
                let b = if row == r1 && !linewise { (c1 + 1).min(len.max(1)) } else { len };
                let x0 = char_x(row, a);
                let x1 = char_x(row, b).max(x0 + cell * s * 0.6);
                body = body.child(div().absolute().left(px(x0)).top(px(ly(row))).w(px(x1 - x0)).h(px(lh)).bg(tint(p().accent, 0x30)));
            }
        }
        // The bracket matching the one at the cursor.
        if focused && e.mode == Mode::Normal {
            if let Some((br, bc)) = e.matching_bracket() {
                let here = (e.row, (e.col..e.lines[e.row].len()).find(|&c| "()[]{}".contains(e.lines[e.row][c])).unwrap_or(e.col));
                for (r, c) in [here, (br, bc)] {
                    if r >= first && r < last {
                        let x = char_x(r, c);
                        body = body.child(
                            div().absolute().left(px(x)).top(px(ly(r) + 1.0)).w(px(char_x(r, c + 1) - x)).h(px(lh - 2.0)).rounded(px(2.0)).border_1().border_color(tint(p().muted, 0x99)),
                        );
                    }
                }
            }
        }
        // Gutter.
        body = body.child(div().absolute().left(px(0.0)).top(px(0.0)).w(px(g.gutter)).h_full().bg(rgb(p().paper)).border_r_1().border_color(rgb(p().rule)));
        for (k, row) in (first..last).enumerate() {
            let y = ly(row);
            let num_color = if row == e.row { p().muted } else { p().faint };
            body = body.child(
                div()
                    .absolute()
                    .left(px(0.0))
                    .top(px(y))
                    .w(px(g.gutter - cell * s * 0.9))
                    .h(px(lh))
                    .flex()
                    .items_center()
                    .justify_end()
                    .text_size(px(code::FONT * s * 0.82))
                    .text_color(rgb(num_color))
                    .child((row + 1).to_string()),
            );
            // The text, its tokens coloured, tabs drawn as spaces.
            let mut text = String::new();
            let mut runs = Vec::new();
            let mut at = 0usize;
            for t in tokens.get(k).map(|t| t.as_slice()).unwrap_or(&[]) {
                let mut piece = String::with_capacity(t.text.len());
                for c in t.text.chars() {
                    if c == '\t' {
                        let w = 4 - at % 4;
                        piece.extend(std::iter::repeat_n(' ', w));
                        at += w;
                    } else {
                        piece.push(c);
                        at += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0).max(1);
                    }
                }
                let f = Font {
                    weight: if t.bold { FontWeight::BOLD } else { FontWeight::NORMAL },
                    style: if t.italic { FontStyle::Italic } else { FontStyle::Normal },
                    ..base.clone()
                };
                runs.push(TextRun { len: piece.len(), font: f, color: hsla(t.color), background_color: None, underline: None, strikethrough: None });
                text.push_str(&piece);
            }
            if text.is_empty() {
                continue;
            }
            // Clip what scrolled left under the gutter.
            body = body.child(
                div()
                    .absolute()
                    .left(px(g.gutter))
                    .top(px(y))
                    .right(px(0.0))
                    .h(px(lh))
                    .overflow_hidden()
                    .child(div().absolute().left(px(lx(code::PAD) - g.gutter)).top(px(0.0)).whitespace_nowrap().child(StyledText::new(text).with_runs(runs))),
            );
        }
        // The cursor: a block in normal mode, a bar while typing.
        if focused && e.mode != Mode::Command && e.row >= first && e.row < last {
            let x = char_x(e.row, e.col);
            let w = (char_x(e.row, e.col + 1) - x).max(cell * s);
            let y = ly(e.row);
            let cursor = if e.mode == Mode::Insert {
                div().absolute().left(px(x - 1.0)).top(px(y + 2.0)).w(px(2.0)).h(px(lh - 4.0)).bg(rgb(p().accent))
            } else {
                div().absolute().left(px(x)).top(px(y + 2.0)).w(px(w)).h(px(lh - 4.0)).rounded(px(2.0)).bg(tint(p().accent, 0x60))
            };
            body = body.child(cursor);
        }
        // The agent's notes beside the code.
        for note in &doc.notes {
            let y = CODE_TOP + (note.y - doc.scroll) * s;
            if y < -40.0 || y > g.body.h {
                continue;
            }
            body = body.child(
                div()
                    .absolute()
                    .left(px(lx(doc.note_x(note, cell))))
                    .top(px(y))
                    .max_w(px(360.0 * s))
                    .font_family(serif())
                    .italic()
                    .text_size(px(note.size * s))
                    .line_height(px(note.size * s * 1.25))
                    .text_color(rgb(theme::ink(note.color)))
                    .child(note.text.clone()),
            );
        }
        // Ink: the human's and the agent's, in code px, scrolled and scaled with the text.
        let (top, bottom) = (doc.scroll - 40.0, doc.scroll + g.view_h + 40.0);
        let mut visible: Vec<Painted> = doc
            .ink
            .iter()
            .filter_map(|st| {
                let (outline, b) = st.shape();
                (b[3] > top && b[1] < bottom).then(|| (outline, theme::ink(st.color), st.alpha()))
            })
            .collect();
        if let Some(a) = self.anims.front().filter(|a| matches!(a.target, Target::Code)) {
            let partial = Stroke { samples: a.stroke.samples[..a.shown.min(a.stroke.samples.len())].to_vec(), ..a.stroke.clone() };
            visible.push((Rc::new(partial.outline()), theme::ink(partial.color), partial.alpha()));
        }
        let hover = self.code_hover.filter(|_| self.window_active);
        let (tool, ink_color) = (self.effective_tool(), theme::ink(COLORS[self.color]));
        let (x0, y0) = (g.x0, g.y0);
        body = body.child(
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    for (outline, color, alpha) in &visible {
                        ui::paint_polygon_at(window, outline, x0, y0, s, *color, *alpha);
                    }
                    if let Some((x, y)) = hover {
                        match tool {
                            Tool::Eraser => ui::ring(window, x, y, ERASER_R * s, p().muted, 0.9),
                            Tool::Marker => ui::dot(window, x, y, 6.0 * s, ink_color, 0.35),
                            _ => ui::dot(window, x, y, 1.8, ink_color, 0.9),
                        }
                    }
                },
            )
            .absolute()
            .size_full(),
        );
        body.on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                this.focus.focus(window);
                let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                this.code_drag = this.code_click(x, y);
                cx.stop_propagation();
                cx.notify();
            }),
        )
        .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
            if this.mouse.take().is_some() {
                cx.notify();
            }
            let Some(from) = this.code_drag.filter(|_| ev.dragging()) else { return };
            let (Some(g), cell) = (this.code_geom(), this.code_cell) else { return };
            let (x, y) = g.to_code(f32::from(ev.position.x), f32::from(ev.position.y));
            if let Some(doc) = this.code.as_mut() {
                let (row, col) = doc.hit(x, y, cell);
                if (row, col) != from || doc.editor.mode == Mode::Visual {
                    if doc.editor.mode != Mode::Visual {
                        doc.editor.mode = Mode::Visual;
                        doc.editor.anchor = from;
                    }
                    doc.editor.row = row;
                    doc.editor.col = col.min(doc.editor.lines[row].len().saturating_sub(1));
                }
            }
            cx.notify();
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.code_drag = None;
                cx.notify();
            }),
        )
        .on_scroll_wheel(cx.listener(|this, ev: &ScrollWheelEvent, _, cx| {
            let d = ev.delta.pixel_delta(px(code::LH * this.side_scale));
            let view = this.code_geom().map(|g| g.view_h);
            let s = this.side_scale;
            if let (Some(doc), Some(h)) = (this.code.as_mut(), view) {
                doc.scroll -= f32::from(d.y) / s;
                doc.scroll_x -= f32::from(d.x) / s;
                doc.clamp_scroll(h);
            }
            cx.stop_propagation();
            cx.notify();
        }))
        .into_any_element()
    }

    fn render_config(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(config) = &self.config else { return div().into_any_element() };
        let hint = |text: &'static str| div().font_family(mono()).text_size(px(11.0)).text_color(rgb(p().faint)).child(text);
        let heading = |text: String| {
            div().font_family(mono()).text_size(px(10.5)).text_color(rgb(p().terra)).child(text)
        };
        let mut card = div()
            .w(px(460.0))
            .p(px(16.0))
            .rounded(px(16.0))
            .bg(rgb(p().card))
            .border_1()
            .border_color(rgb(p().card_border))
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .text_color(rgb(p().ink))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        if let Some(picker) = &config.picker {
            let matches = self.picker_matches(picker);
            let sel = picker.sel.min(matches.len().saturating_sub(1));
            const SHOWN: usize = 9;
            let start = sel.saturating_sub(SHOWN / 2).min(matches.len().saturating_sub(SHOWN));
            let query = if picker.query.is_empty() {
                div().text_color(rgb(p().faint)).child("type to filter…")
            } else {
                div().child(format!("{}▏", picker.query))
            };
            card = card
                .child(heading(match picker.kind {
                    PickKind::Font(role) => format!("{} FONT", role.label().to_uppercase()),
                    PickKind::Model => "MODEL".into(),
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .h(px(36.0))
                        .px(px(12.0))
                        .rounded(px(10.0))
                        .bg(rgb(p().surface))
                        .border_1()
                        .border_color(rgb(p().rule_strong))
                        .font_family(mono())
                        .text_size(px(13.0))
                        .child(query)
                        .child(div().flex_1())
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(rgb(p().faint))
                                .child(format!("{} of {}", if matches.is_empty() { 0 } else { sel + 1 }, matches.len())),
                        ),
                );
            let mut list = div().flex().flex_col().gap(px(2.0)).min_h(px(SHOWN as f32 * 34.0));
            for (i, (value, label)) in matches.iter().enumerate().skip(start).take(SHOWN) {
                let picked = i == sel;
                let (is_default, is_current) = match picker.kind {
                    PickKind::Font(role) => (value.as_ref() == role.default_family(), false),
                    PickKind::Model => (value.as_ref() == DEFAULT_MODEL, *value == picker.before),
                };
                let name = match picker.kind {
                    PickKind::Font(_) => div().font_family(value.clone()).text_size(px(16.0)).child(label.clone()),
                    PickKind::Model => div()
                        .flex()
                        .items_baseline()
                        .gap(px(8.0))
                        .min_w_0()
                        .child(div().flex_none().text_size(px(15.0)).child(label.clone()))
                        .child(div().truncate().font_family(mono()).text_size(px(11.0)).text_color(rgb(p().faint)).child(value.clone())),
                };
                list = list.child(
                    div()
                        .flex()
                        .items_center()
                        .h(px(32.0))
                        .px(px(12.0))
                        .rounded(px(8.0))
                        .when(picked, |d| d.bg(rgb(p().sunken)))
                        .child(div().w(px(3.0)).h(px(16.0)).mr(px(10.0)).rounded(px(1.5)).when(picked, |d| d.bg(rgb(p().accent))))
                        .child(name)
                        .child(div().flex_1())
                        .when(is_current, |d| d.child(hint("current")))
                        .when(is_default && !is_current, |d| d.child(hint("default")))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if let Some(p) = this.config.as_mut().and_then(|c| c.picker.as_mut()) {
                                    p.sel = i;
                                }
                                this.picker_preview();
                                this.close_picker(true);
                                cx.notify();
                            }),
                        ),
                );
            }
            if matches.is_empty() {
                let none = if matches!(picker.kind, PickKind::Model) { "No model matches" } else { "No family matches" };
                list = list.child(div().px(px(12.0)).py(px(8.0)).text_color(rgb(p().muted)).child(none));
            }
            card = card.child(list).child(div().h(px(1.0)).bg(rgb(p().rule)));
            match picker.kind {
                PickKind::Font(role) => {
                    let sample = matches.get(sel).map(|(v, _)| v.clone()).unwrap_or_else(|| theme::family(role));
                    card = card.child(
                        div()
                            .px(px(12.0))
                            .py(px(6.0))
                            .font_family(sample)
                            .text_size(px(18.0))
                            .text_color(rgb(p().ink2))
                            .child("Sphinx of black quartz, judge my vow. 0123"),
                    );
                }
                PickKind::Model => {
                    card = card.child(
                        div()
                            .px(px(12.0))
                            .py(px(6.0))
                            .text_size(px(13.0))
                            .text_color(rgb(p().muted))
                            .child("Applies from the agent's next reply; the conversation carries over."),
                    );
                }
            }
            card = card.child(hint("type to filter · ↑↓ move · ⏎ keep · esc back"));
        } else {
            card = card.child(heading("SETTINGS".into()));
            for (i, row) in CONFIG_ROWS.iter().copied().enumerate() {
                let picked = i == config.row;
                let (label, covers) = match row {
                    ConfigRow::Theme => ("Theme", None),
                    ConfigRow::Messages => ("Top messages", Some("temporary notices and errors")),
                    ConfigRow::Fingers => ("Fingers", Some(if self.finger_draw { "draw, like the pen" } else { "scroll and tap; only the pen draws" })),
                    ConfigRow::Font(role) => (role.label(), Some(role.covers())),
                    ConfigRow::Size => ("Text size", None),
                    ConfigRow::Model => ("Model", Some("the agent's replies")),
                };
                let chevron = |text: &'static str, dir: i32| {
                    div()
                        .px(px(6.0))
                        .text_color(rgb(p().faint))
                        .child(text)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                if let Some(c) = &mut this.config {
                                    c.row = i;
                                }
                                this.config_change(row, dir, window);
                                cx.notify();
                            }),
                        )
                };
                let value = match row {
                    ConfigRow::Theme => {
                        let pill = |text: &'static str, dark: bool| {
                            let on = theme::dark() == dark;
                            div()
                                .px(px(12.0))
                                .py(px(4.0))
                                .rounded_full()
                                .text_size(px(13.0))
                                .when(on, |d| d.bg(rgb(p().ink_dark)).text_color(rgb(p().paper)))
                                .when(!on, |d| d.text_color(rgb(p().muted)))
                                .child(text)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        if let Some(c) = &mut this.config {
                                            c.row = i;
                                        }
                                        if theme::dark() != dark {
                                            this.set_dark(dark);
                                        }
                                        cx.notify();
                                    }),
                                )
                        };
                        div()
                            .flex()
                            .p(px(3.0))
                            .rounded_full()
                            .bg(rgb(p().sunken))
                            .child(pill("Light", false))
                            .child(pill("Dark", true))
                            .into_any_element()
                    }
                    ConfigRow::Fingers | ConfigRow::Messages => {
                        let messages = row == ConfigRow::Messages;
                        let (off_label, on_label, current) = if messages {
                            ("Off", "On", self.show_messages)
                        } else {
                            ("Scroll", "Draw", self.finger_draw)
                        };
                        let pill = |text: &'static str, enabled: bool| {
                            let on = current == enabled;
                            div()
                                .px(px(12.0))
                                .py(px(4.0))
                                .rounded_full()
                                .text_size(px(13.0))
                                .when(on, |d| d.bg(rgb(p().ink_dark)).text_color(rgb(p().paper)))
                                .when(!on, |d| d.text_color(rgb(p().muted)))
                                .child(text)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        if let Some(c) = &mut this.config {
                                            c.row = i;
                                        }
                                        if messages {
                                            this.set_show_messages(enabled);
                                        } else {
                                            this.set_finger_draw(enabled);
                                        }
                                        cx.notify();
                                    }),
                                )
                        };
                        div()
                            .flex()
                            .p(px(3.0))
                            .rounded_full()
                            .bg(rgb(p().sunken))
                            .child(pill(off_label, false))
                            .child(pill(on_label, true))
                            .into_any_element()
                    }
                    ConfigRow::Font(role) => {
                        let family = theme::family(role);
                        div()
                            .flex()
                            .items_center()
                            .child(chevron("‹", -1))
                            .child(div().font_family(family.clone()).text_size(px(16.0)).child(family))
                            .child(chevron("›", 1))
                            .into_any_element()
                    }
                    ConfigRow::Size => div()
                        .flex()
                        .items_center()
                        .font_family(mono())
                        .text_size(px(13.0))
                        .child(chevron("‹", -1))
                        .child(format!("{:.0}%", self.text_scale * 100.0))
                        .child(chevron("›", 1))
                        .into_any_element(),
                    ConfigRow::Model => div()
                        .flex()
                        .items_center()
                        .text_size(px(14.0))
                        .child(chevron("‹", -1))
                        .child(match &self.model {
                            Some(id) => self.model_name(id),
                            None => "starting…".into(),
                        })
                        .child(chevron("›", 1))
                        .into_any_element(),
                };
                card = card.child(
                    div()
                        .flex()
                        .items_center()
                        .h(px(50.0))
                        .px(px(12.0))
                        .rounded(px(10.0))
                        .when(picked, |d| d.bg(rgb(p().sunken)))
                        .child(div().w(px(3.0)).h(px(18.0)).mr(px(10.0)).rounded(px(1.5)).when(picked, |d| d.bg(rgb(p().accent))))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .child(div().text_size(px(13.0)).text_color(rgb(p().muted)).child(label))
                                .when_some(covers, |d, c| d.child(div().text_size(px(11.0)).text_color(rgb(p().faint)).child(c))),
                        )
                        .child(div().flex_1())
                        .child(value)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                if let Some(c) = &mut this.config {
                                    c.row = i;
                                }
                                if matches!(row, ConfigRow::Font(_) | ConfigRow::Model) {
                                    this.config_change(row, 0, window);
                                }
                                cx.notify();
                            }),
                        ),
                );
            }
            card = card.child(div().pt(px(4.0)).child(hint("j/k move · h/l change · ⏎ pick from list · r reset · esc close")));
        }

        div()
            .absolute()
            .left(px(0.0))
            .top(px(0.0))
            .size_full()
            .occlude()
            .bg(tint(0x000000, 0x1c))
            .flex()
            .justify_center()
            .items_start()
            .pt(px(90.0))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.close_picker(false);
                    this.config = None;
                    cx.notify();
                }),
            )
            .on_scroll_wheel(cx.listener(|this, e: &ScrollWheelEvent, _, cx| {
                cx.stop_propagation();
                let dy = f32::from(e.delta.pixel_delta(px(34.0)).y);
                let count = this.config.as_ref().and_then(|c| c.picker.as_ref()).map(|p| this.picker_matches(p).len());
                if let (Some(count), Some(p)) = (count, this.config.as_mut().and_then(|c| c.picker.as_mut())) {
                    let steps = (dy.abs() / 34.0).round().max(1.0) as usize;
                    p.sel = if dy < 0.0 { (p.sel + steps).min(count.saturating_sub(1)) } else { p.sel.saturating_sub(steps) };
                    this.picker_preview();
                    cx.notify();
                }
            }))
            .child(card)
            .into_any_element()
    }

    fn render_composer(&mut self, window: &mut Window) -> AnyElement {
        let (rows, line_xs) = editor_layout(window, &self.editor, col_w() - EDITOR_GUTTER);
        self.rows = rows;
        self.line_xs = line_xs;
        if std::mem::take(&mut self.reveal_transcript) {
            if let Some(top) = self.composer_top() {
                let y = top + self.cursor_vrow() as f32 * EDITOR_LH;
                if let Some(target) = transcript_scroll_target(self.scroll, self.vh(), y) {
                    self.scroll_target = Some(target);
                }
            }
        }
        let show = self.window_active && !self.side_focused() && self.thread.is_none() && self.comment.is_none() && self.term_focus.is_none();
        let placeholder = if self.nb.blocks.is_empty() { "Think out loud. Draw anywhere." } else { "" };
        let text = editor_view(&self.editor, &self.rows, &self.line_xs, show, placeholder);
        let m = self.measured.clone();
        let text = text.child(probe(move |b| {
            m.borrow_mut().editor_origin = (f32::from(b.origin.x), f32::from(b.origin.y));
        }));
        // Asking about part of the code: say which, above what's being typed.
        let chip = self.code_ask.as_ref().map(|a| {
            div()
                .flex()
                .items_center()
                .gap(zp(8.0))
                .mb(zp(6.0))
                .pl(zp(10.0))
                .border_l_2()
                .border_color(rgb(p().accent))
                .text_size(zp(13.0))
                .text_color(rgb(p().muted))
                .child(format!("about {}", a.label))
                .child(div().text_size(zp(11.0)).text_color(rgb(p().faint)).child("esc to drop"))
        });
        div()
            .flex()
            .gap(zp(12.0))
            .items_start()
            .child(Self::you().w(zp(EDITOR_GUTTER - 12.0)))
            .child(div().flex_1().min_w_0().flex().flex_col().children(chip).child(text))
            .into_any_element()
    }
}

impl Pad {
    /// Where blocks 0..=`upto` sit at the column's current width, laid out now instead of read
    /// back from the last paint.
    fn premeasure(&mut self, upto: usize, window: &mut Window, cx: &mut Context<Self>) {
        let z = self.zoom;
        let n = self.nb.blocks.len();
        let mut top = COLUMN_TOP;
        let mut tops = Vec::with_capacity(upto.min(n) + 1);
        for (i, b) in self.nb.blocks.iter().enumerate().take(upto + 1) {
            let mut el = div().w(zp(col_w())).relative().child(self.render_block(i, b)).into_any_element();
            let space = gpui::size(gpui::AvailableSpace::Definite(zp(col_w())), gpui::AvailableSpace::MaxContent);
            let h = f32::from(el.layout_as_root(space, window, cx).height) / z;
            tops.push((top, h));
            top += h + BLOCK_GAP;
        }
        // Before borrowing: ink_room reads the measurements too.
        let room = if upto >= n { self.ink_room() } else { 0.0 };
        let mut m = self.measured.borrow_mut();
        m.blocks.resize(n + 1, (0.0, 0.0));
        for (i, t) in tops.into_iter().enumerate() {
            m.blocks[i] = t;
        }
        if upto >= n {
            // The composer: only its top is known without laying it out.
            m.blocks[n].0 = top + if room > 0.0 { room + BLOCK_GAP } else { 0.0 };
        }
    }
}

fn notebook_column() -> gpui::Div {
    div()
        .font_family(sans())
        .w(zp(col_w()))
        .flex()
        .flex_col()
        .gap(zp(BLOCK_GAP))
        .pt(zp(COLUMN_TOP))
}

fn opening_scroll(bottom: f32, ink_room: f32, height: f32) -> f32 {
    let top = bottom + BLOCK_GAP + if ink_room > 0.0 { ink_room + BLOCK_GAP } else { 0.0 };
    (top + 260.0 - height).max(0.0)
}

impl Render for Pad {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let size = window.viewport_size();
        // Settle the side panel before measuring. Its width affects text wrapping.
        if self.opening_notebook {
            if let Some(side) = self.side.as_mut() {
                side.from = if side.open { 1.0 } else { 0.0 };
            }
        }
        self.window_w = f32::from(size.width);
        self.viewport = ((self.window_w - self.side_room()).max(1.0), f32::from(size.height));
        // A narrow window shows the whole notebook smaller instead of cropping it,
        // so handwriting stays where it was written relative to the text.
        // The column keeps clear margins (the rail, the notebooks button) however narrow the notebook gets: it shrinks first.
        // Margins in proportion to the notebook's width: wide enough to clear the timeline at the right edge,
        // never the full NB_MARGIN when the notebook is narrow.
        let vw = self.viewport.0;
        let margin = (vw * 0.06).clamp(48.0, NB_MARGIN);
        let fit = (vw - 2.0 * margin) / COL_W;
        self.zoom = fit.clamp(MIN_ZOOM, 1.0) * self.text_scale;
        ZOOM.with(|z| z.set(self.zoom));
        // Bigger text wraps in a narrower column, inside the same margins.
        let room = (vw - 2.0 * margin) / self.zoom;
        COL.with(|c| c.set(room.clamp(COL_W * 0.4, COL_W)));
        if let Some((i, frac, fy, left)) = self.keep_view.take() {
            if left == 4 {
                // The text rewraps this frame: measure it at the new width before painting, so no frame
                // is painted at a scroll worked out from where the blocks were.
                self.premeasure(i, window, cx);
            }
            if let Some(&(top, h)) = self.measured.borrow().blocks.get(i) {
                let y = if frac <= 1.0 { top + frac * h } else { top + h + (frac - 1.0) / self.zoom };
                self.scroll = (y - fy / self.zoom).max(0.0);
                self.scroll_target = None;
                self.momentum = 0.0;
            }
            if left > 1 {
                self.keep_view = Some((i, frac, fy, left - 1));
                window.request_animation_frame();
            }
        }
        self.scale = window.scale_factor();
        // Pages the book no longer shows give their GPU textures back.
        for img in self.book_retired.drain(..) {
            let _ = window.drop_image(img);
        }
        if let Some(b) = self.book.as_mut() {
            for img in b.retired.drain(..) {
                let _ = window.drop_image(img);
            }
        }
        self.window_active = window.is_window_active();
        if self.code.is_some() {
            // The code font's cell, so ink and the agent's marks land on the right characters.
            let run = TextRun { len: 10, font: font(mono()), color: hsla(p().ink), background_color: None, underline: None, strikethrough: None };
            let shaped = window.text_system().shape_line("0000000000".into(), px(code::FONT), &[run], None);
            let cell = f32::from(shaped.width) / 10.0;
            if cell > 1.0 {
                self.code_cell = cell;
            }
        }
        if !self.scroll_target.is_some() {
            self.scroll = self.scroll.clamp(0.0, self.max_scroll().max(self.scroll));
        }
        let (w, h) = self.viewport;
        let z = self.zoom;
        let col_left = w / 2.0 - col_w() * z / 2.0;
        let layout = self.layout();
        let ink_color = theme::ink(COLORS[self.color]);
        {
            let mut m = self.measured.borrow_mut();
            m.hits.clear();
            m.blocks.resize(self.nb.blocks.len() + 1, (0.0, 0.0));
            m.figures.retain(|k, _| *k < self.nb.blocks.len());
        }

        self.ink_groups = self.compute_ink_groups();
        self.anchors = self.compute_anchors();
        self.anchor_index = self.anchors.iter().enumerate().map(|(i, (a, _))| (*a, i)).collect();
        if self.thread.is_some_and(|t| !self.anchor_index.contains_key(&t)) {
            self.thread = None;
        }
        if self.thread.is_none() || self.sel_from.is_some_and(|(a, _)| !self.anchor_index.contains_key(&a)) {
            self.sel_from = None;
        }
        if let Some(t) = self.thread {
            self.caret = self.caret.min(last_char(self.anchor_text(t)));
        }
        if let Some(c) = &self.comment {
            self.comment_rows = editor_layout(window, &c.editor, col_w() - EDITOR_GUTTER - 24.0);
        }
        // Blocks well off screen are not laid out or painted: a spacer of their measured height
        // stands in, and what was measured of them (anchors, text) is kept. Every block is drawn
        // whenever the column's geometry changes, so the heights stay true.
        let geom = (col_w(), self.zoom);
        let cull = {
            let m = self.measured.borrow();
            let vh = self.vh();
            let (lo, hi) = (self.scroll - vh, self.scroll + 2.0 * vh);
            let target = self.scroll_target.filter(|t| *t != f32::MAX);
            let ok = self.culled_geom == geom && !self.opening_notebook;
            (0..self.nb.blocks.len())
                .map(|i| {
                    let Some(&(top, h)) = m.blocks.get(i).filter(|_| ok) else { return None };
                    let near = |at: f32| top + h >= at - vh && top <= at + 2.0 * vh;
                    (h > 0.0 && (top + h < lo || top > hi) && !target.is_some_and(near)).then_some(h)
                })
                .collect::<Vec<Option<f32>>>()
        };
        self.culled_geom = geom;
        {
            let mut m = self.measured.borrow_mut();
            let kept = |a: &Anchor| cull.get(a.block).is_some_and(|c| c.is_some());
            m.anchors.retain(|a, _| kept(a));
            m.layouts.retain(|a, _| kept(a));
            m.comment = None;
        }
        // Measure the incoming conversation before its first paint. The outgoing
        // notebook's positions and scroll animations must never drive this one.
        let room = if std::mem::take(&mut self.opening_notebook) {
            let bottom = if self.nb.blocks.is_empty() {
                COLUMN_TOP - BLOCK_GAP
            } else {
                let mut blocks = notebook_column()
                    .children(self.nb.blocks.iter().enumerate().map(|(i, b)| {
                        div().relative().child(self.render_block(i, b))
                    }))
                    .into_any_element();
                let space = gpui::size(gpui::AvailableSpace::Definite(zp(col_w())), gpui::AvailableSpace::MaxContent);
                f32::from(blocks.layout_as_root(space, window, cx).height) / z
            };
            let room = self.ink_room_after(bottom);
            self.scroll = opening_scroll(bottom, room, self.vh());
            room
        } else {
            self.ink_room()
        };
        let scroll = self.scroll;
        let mut root = div()
            .id("notebook")
            .relative()
            .size_full()
            .bg(rgb(p().paper))
            .font_family(sans())
            .text_color(rgb(p().ink_dark))
            .overflow_hidden()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, e: &KeyDownEvent, window, cx| this.on_key(e, window, cx)))
            .on_scroll_wheel(cx.listener(|this, e: &ScrollWheelEvent, _, cx| {
                let d = e.delta.pixel_delta(px(40.0));
                let dy = -f32::from(d.y);
                if matches!(e.delta, gpui::ScrollDelta::Pixels(_)) {
                    if this.gesture.is_some() || this.pen_down { return; }
                    let at = SystemTime::now();
                    if this.pad_last.is_none() {
                        this.motion.start(at);
                    }
                    this.motion.drag(at, dy);
                    this.pad_last = Some((Instant::now(), at));
                    this.scroll_by(dy / this.zoom);
                } else {
                    this.pad_last = None;
                    this.glide_by(dy / this.zoom);
                }
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &MouseDownEvent, window, cx| {
                    this.focus.focus(window);
                    this.focus_side(false);
                    let (x, y) = (f32::from(e.position.x), f32::from(e.position.y));
                    // The mouse never draws: only the pen and fingers make marks.
                    if let Some(action) = this.hit(x, y) {
                        this.press(action, (x, y), cx);
                    } else if this.click_editor(x, y) {
                        this.thread = None;
                        this.sel_from = None;
                        this.term_focus = None;
                    } else {
                        let doc = this.to_doc(x, y);
                        let hit = this
                            .measured
                            .borrow()
                            .anchors
                            .iter()
                            .find(|(_, r)| r.contains(doc.0, doc.1))
                            .map(|(a, _)| *a);
                        let in_focused_terminal = |a: Anchor| {
                            this.term_focus.is_some_and(|id| matches!(this.nb.blocks.get(a.block), Some(Block::Terminal { id: t, .. }) if *t == id))
                        };
                        match hit {
                            Some(a) if in_focused_terminal(a) => {}
                            Some(a) => {
                                this.term_focus = None;
                                this.editor.mode = Mode::Normal;
                                this.thread = Some(a);
                                this.caret = this.index_at(a, e.position);
                                this.sel_from = Some((a, this.caret));
                                this.sel_lines = false;
                                this.mouse_select = true;
                            }
                            None => {}
                        }
                    }
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| {
                let (x, y) = (f32::from(e.position.x), f32::from(e.position.y));
                this.mouse = Some((x, y));
                if e.dragging() && this.mouse_select {
                    let doc = this.to_doc(x, y);
                    let hit = this.measured.borrow().anchors.iter().find(|(_, r)| r.contains(doc.0, doc.1)).map(|(a, _)| *a);
                    if let (Some(a), Some((from, from_off))) = (hit, this.sel_from) {
                        let i = this.index_at(a, e.position);
                        let after = (this.anchor_index.get(&a), a == from, i) > (this.anchor_index.get(&from), true, from_off);
                        this.thread = Some(a);
                        // The selection takes in the char under the cursor: dragging forward, stop short of the pointer.
                        this.caret = if after && (a != from || i > from_off) { prev_char(this.anchor_text(a), i) } else { i };
                    }
                } else if e.dragging() {
                    this.drag((x, y));
                }
                cx.notify();
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if std::mem::take(&mut this.mouse_select) && this.sel_from == this.thread.map(|t| (t, this.caret)) {
                        this.sel_from = None; // a click: just the cursor
                    }
                    this.release();
                    this.end();
                    cx.notify();
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.release();
                    this.end();
                    cx.notify();
                }),
            );
        if self.pen_in_range {
            root = root.cursor_none(CursorStyle::None);
        }

        // ---- the document column (scrolls)
        let mut column = notebook_column().absolute().left(px(col_left)).top(px(-scroll * z));
        for (i, block) in self.nb.blocks.iter().enumerate() {
            let m = self.measured.clone();
            if let Some(h) = cull[i] {
                column = column.child(div().relative().h(zp(h)).child(probe(move |b| {
                    if let Some(slot) = m.borrow_mut().blocks.get_mut(i) {
                        slot.0 = f32::from(b.origin.y) / z + scroll;
                    }
                })));
                continue;
            }
            column = column.child(
                div()
                    .relative()
                    .child(self.render_block(i, block))
                    .child(probe(move |b| {
                        let mut mm = m.borrow_mut();
                        if let Some(slot) = mm.blocks.get_mut(i) {
                            *slot = (f32::from(b.origin.y) / z + scroll, f32::from(b.size.height) / z);
                        }
                    })),
            );
        }
        if room > 0.0 {
            column = column.child(div().h(zp(room)));
        }
        let composer = self.render_composer(window);
        let n = self.nb.blocks.len();
        let m = self.measured.clone();
        column = column.child(
            div().relative().child(composer).child(probe(move |b| {
                if let Some(slot) = m.borrow_mut().blocks.get_mut(n) {
                    *slot = (f32::from(b.origin.y) / z + scroll, f32::from(b.size.height) / z);
                }
            })),
        );
        root = root.child(column);

        // ---- free ink and labels on the page
        let mut visible: Vec<Painted> = Vec::new();
        for s in &self.nb.ink {
            let (outline, b) = s.shape();
            if b[3] > scroll - 20.0 && b[1] < scroll + h / z + 20.0 {
                visible.push((outline, theme::ink(s.color), s.alpha()));
            }
        }
        if let Some(a) = self.anims.front().filter(|a| matches!(a.target, Target::Page)) {
            let partial = Stroke {
                samples: a.stroke.samples[..a.shown.min(a.stroke.samples.len())].to_vec(),
                ..a.stroke.clone()
            };
            visible.push((Rc::new(partial.outline()), theme::ink(partial.color), partial.alpha()));
        }
        root = root.child(
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    for (outline, color, alpha) in &visible {
                        ui::paint_polygon_at(window, outline, w / 2.0, -scroll * z, z, *color, *alpha);
                    }
                },
            )
            .absolute()
            .size_full(),
        );
        for g in &self.ink_groups {
            let a = Anchor { block: INK_BLOCK, part: 0, item: g.key as usize };
            self.measured.borrow_mut().anchors.insert(a, g.rect);
            let focused = self.thread == Some(a);
            if focused || self.sel_range(a).is_some() {
                let pad = 10.0;
                root = root.child(
                    div()
                        .absolute()
                        .left(px(w / 2.0 + (g.rect.x - pad) * z))
                        .top(px((g.rect.y - pad - scroll) * z))
                        .w(zp(g.rect.w + 2.0 * pad))
                        .h(zp(g.rect.h + 2.0 * pad))
                        .rounded(zp(8.0))
                        .bg(tint(p().accent, 0x0f))
                        .border_1()
                        .border_color(if focused { rgb(p().accent).into() } else { tint(p().accent, 0x55) }),
                );
            }
        }
        if let Some(c) = self.comment.as_ref().filter(|c| c.at.block == INK_BLOCK) {
            if let Some(g) = self.ink_groups.iter().find(|g| g.key as usize == c.at.item) {
                root = root.child(
                    div().absolute().left(px(col_left)).top(px((g.rect.y + g.rect.h + 18.0 - scroll) * z)).w(zp(col_w())).child(self.comment_box(c)),
                );
            }
        }
        // Badges on marks made while dictating, so the ‹N› tags can be told apart: pinned just above and
        // left of where each mark began, so they stay put as strokes join it.
        let live: Vec<&dictation::Mark> = self.dictation.iter().flat_map(|d| d.marks.iter()).chain(self.dictated.iter()).collect();
        for m in live {
            let Some((x, y)) = m.at else { continue };
            if y < scroll - 40.0 || y > scroll + h / z + 40.0 {
                continue;
            }
            root = root.child(
                div()
                    .absolute()
                    .left(px(w / 2.0 + x * z - 20.0))
                    .top(px((y - scroll) * z - 16.0))
                    .px(px(5.0))
                    .h(px(15.0))
                    .rounded(px(4.0))
                    .bg(rgb(p().terra))
                    .flex()
                    .items_center()
                    .font_family(sans())
                    .text_size(px(10.5))
                    .text_color(rgb(p().paper))
                    .child(m.n.to_string()),
            );
        }
        for note in self.nb.notes.iter().filter(|n| n.y > scroll - 200.0 && n.y < scroll + h / z) {
            root = root.child(note_el(note, w / 2.0 + note.x * z, (note.y - scroll) * z));
        }

        // ---- an agent asking before a consequential browser action
        if let Some((_, what)) = &self.confirm {
            let button = |label: &'static str, action: Action, dark: bool| {
                let m = self.measured.clone();
                div()
                    .relative()
                    .px(px(14.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .text_size(px(13.0))
                    .when(dark, |d| d.bg(rgb(p().ink)).text_color(rgb(p().paper)))
                    .when(!dark, |d| d.border_1().border_color(rgb(p().rule_strong)).text_color(rgb(p().ink2)))
                    .child(label)
                    .child(probe(move |b| m.borrow_mut().hits.push((screen_rect(b), action))))
            };
            root = root.child(
                div()
                    .absolute()
                    .left(px((w / 2.0 - 280.0).max(16.0)))
                    .bottom(px(STATUS_H + 18.0))
                    .w(px(560.0_f32.min(w - 32.0)))
                    .p(px(14.0))
                    .rounded(px(10.0))
                    .bg(rgb(p().surface))
                    .border_1()
                    .border_color(rgb(p().accent))
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(div().text_size(px(11.5)).text_color(rgb(p().muted)).child("THE AGENT WANTS TO, IN YOUR BROWSER"))
                    .child(div().text_size(px(15.0)).line_height(px(22.0)).text_color(rgb(p().ink)).child(what.clone()))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap_2()
                            .child(button("Deny  n", Action::Deny, false))
                            .child(button("Allow  y", Action::Allow, true)),
                    ),
            );
        }

        // ---- checkpoint rail
        let rail = self.rail();
        if !rail.is_empty() {
            let current = self.current_block().and_then(|i| {
                rail.iter().rev().find(|m| m.1 <= i).map(|m| m.1)
            });
            let hover = self
                .mouse
                .or(self.pen_hover)
                .filter(|(x, _)| *x > w - 46.0)
                .and_then(|(x, y)| self.rail_hit(x, y));
            // Faint over the text, so it doesn't compete with it; clear while the mouse or pen is near that edge.
            let near = self
                .mouse
                .or(self.pen_hover)
                .is_some_and(|(x, y)| x > w - 90.0 && x <= w && y < h - STATUS_H);
            let mut tip = None;
            for (y, block, recap) in &rail {
                let is_hover = hover == Some(Action::Jump(*block));
                let selected = Some(*block) == current || is_hover;
                let accent = match recap.kind {
                    Kind::Summary => p().muted,
                    Kind::Concept => p().user,
                    Kind::Breakthrough => p().ok,
                    Kind::Milestone => p().terra,
                };
                let highlight = recap.kind != Kind::Summary;
                let (wdt, color) = match (near, highlight, selected) {
                    (true, true, true) => (24.0, tint(accent, 0xff)),
                    (true, true, false) => (18.0, tint(accent, 0xb8)),
                    (true, false, true) => (18.0, tint(p().ink_dark, 0xcc)),
                    (true, false, false) => (12.0, tint(p().ink_dark, 0x55)),
                    (false, true, true) => (14.0, tint(accent, 0x55)),
                    (false, true, false) => (10.0, tint(accent, 0x2a)),
                    (false, false, _) => (8.0, tint(p().ink_dark, 0x22)),
                };
                root = root.child(
                    div()
                        .absolute()
                        .right(px(14.0))
                        .top(px(y - 1.0))
                        .w(px(wdt))
                        .h(px(if highlight { 3.0 } else { 2.0 }))
                        .rounded(px(1.5))
                        .bg(color),
                );
                if is_hover && tip.is_none() {
                    tip = Some((*y, accent, recap));
                }
            }
            if let Some((y, accent, recap)) = tip {
                let mut card = div()
                    .absolute()
                    .right(px(48.0))
                    .top(px((y - 22.0).clamp(8.0, (h - 190.0).max(8.0))))
                    .w(px(300.0))
                    .p(px(12.0))
                    .rounded(px(12.0))
                    .bg(rgb(p().card))
                    .border_1()
                    .border_color(rgb(p().card_border))
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_family(mono())
                            .text_color(rgb(accent))
                            .child(recap.kind.label()),
                    )
                    .child(div().font_family(serif()).text_size(px(16.0)).line_height(px(21.0)).child(recap.title.clone()));
                if !recap.summary.is_empty() {
                    card = card.child(div().font_family(sans()).text_size(px(13.0)).line_height(px(18.0))
                        .text_color(rgb(p().card_text)).child(recap.summary.clone()));
                }
                root = root.child(card);
            }
        }

        if let Some(el) = self.render_search(w, h) {
            root = root.child(el);
        }

        // ---- status bar: vim mode and command line on the left, the agent on the right
        {
            let mode = self.editor.mode;
            let left = if mode == Mode::Command {
                div()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .gap(px(12.0))
                    .child(div().flex_none().text_color(rgb(p().ink)).text_size(px(12.5)).child(format!(":{}▏", self.editor.command)))
                    .when_some(completions(self.editor.completion.as_ref()), |d, c| d.child(c))
            } else {
                div().text_color(rgb(p().muted)).child(self.editor.pending_keys())
            };
            let (label, dot) = match (&self.agent_down, &self.model, self.agent_busy) {
                (Some(_), _, _) => ("offline", p().error),
                (None, None, _) => ("starting", p().faint),
                (None, Some(_), true) => ("working", p().accent),
                (None, Some(_), false) if self.jev_pending.is_some() => ("reading your handwriting", p().muted),
                (None, Some(_), false) => ("ready", p().ok),
            };
            let hint = if self.agent_busy { "ctrl⏎ queues" } else { "ctrl⏎ or :w sends" };
            let dot_el = div().size(px(6.0)).rounded_full().bg(rgb(dot));
            let dot_el = if self.agent_busy {
                dot_el
                    .with_animation(
                        "busy-dot",
                        Animation::new(Duration::from_millis(1000)).repeat().with_easing(pulsating_between(0.25, 1.0)),
                        |el, t| el.opacity(t),
                    )
                    .into_any_element()
            } else {
                dot_el.into_any_element()
            };
            root = root.child(
                div()
                    .absolute()
                    .left(px(0.0))
                    .bottom(px(0.0))
                    .w(px(w))
                    .h(px(STATUS_H))
                    .px(px(14.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .bg(rgb(p().paper))
                    .border_t_1()
                    .border_color(rgb(p().rule))
                    .font_family(mono())
                    .text_size(px(11.0))
                    .child(left)
                    .child(div().flex_1())
                    .child(div().text_color(rgb(p().faint)).child(hint))
                    .child(div().w(px(1.0)).h(px(12.0)).bg(rgb(p().rule)))
                    .child(dot_el)
                    .child(div().text_color(rgb(p().muted)).child(label)),
            );
        }

        // ---- the tray (hidden until the floating button opens it)
        let progress = self.tray_progress();
        if let Some(tray) = layout.revealed_tray(progress) {
            if progress < 1.0 {
                window.request_animation_frame();
            }
            let mut tray_el = abs(tray)
                .opacity((progress * 5.0).min(1.0))
                .bg(rgb(p().tray))
                .rounded(px(26.0))
                .border_1()
                .border_color(rgb(p().card_border))
                .shadow_lg()
                .overflow_hidden();
            for (rect, action) in &layout.buttons {
                if !rect.overlaps(tray) {
                    continue;
                }
                let r = rect.relative_to(tray);
                // Stagger by distance from the button; ease past the resting position once.
                let dx = rect.x + rect.w / 2.0 - layout.fab.x - ui::FAB / 2.0;
                let dy = rect.y + rect.h / 2.0 - layout.fab.y - ui::FAB / 2.0;
                let delay = (dx.hypot(dy) / 1800.0).min(0.5);
                let t = ((progress - delay) * 2.0).clamp(0.0, 1.0) - 1.0;
                let pop = 1.0 + t * t * (2.5 * t + 1.5);
                match *action {
                    Action::Tool(tool) => {
                        let raised = tool == self.effective_tool();
                        let lift = (if raised { 4.0 } else { 22.0 }) + 32.0 * (1.0 - pop);
                        let dock = layout.dock;
                        let len = 110.0;
                        let (left, top, cw, ch) = match dock {
                            Dock::Bottom => (0.0, lift, r.w, len),
                            Dock::Top => (0.0, r.h - lift - len, r.w, len),
                            Dock::Left => (r.w - lift - len, 0.0, len, r.h),
                            Dock::Right => (lift, 0.0, len, r.h),
                        };
                        tray_el = tray_el.child(
                            abs(r).child(
                                canvas(
                                    |_, _, _| {},
                                    move |bounds, _, window, _| ui::paint_tool(window, bounds, tool, ink_color, dock),
                                )
                                .absolute()
                                .left(px(left))
                                .top(px(top))
                                .w(px(cw))
                                .h(px(ch)),
                            ),
                        );
                    }
                    Action::Color(i) => {
                        let selected = i == self.color && self.tool != Tool::Eraser;
                        let d = (if selected { 36.0 } else { 28.0 }) * pop;
                        let mut swatch = div().size(px(d)).rounded_full().bg(rgb(theme::ink(COLORS[i])));
                        if selected {
                            swatch = swatch.border_3().border_color(rgb(0xffffff)).shadow_md();
                        }
                        tray_el = tray_el.child(abs(r).flex().items_center().justify_center().child(swatch));
                    }
                    Action::Undo | Action::Redo => {
                        let enabled = if *action == Action::Undo { self.history.can_undo() } else { self.history.can_redo() };
                        let mirror = *action == Action::Redo;
                        tray_el = tray_el.child(abs(r).child(
                            canvas(
                                |_, _, _| {},
                                move |bounds, _, window, _| ui::paint_arrow(window, bounds, mirror, if enabled { 1.0 } else { 0.3 }),
                            )
                            .size_full(),
                        ));
                    }
                    Action::Compose => {
                        tray_el = tray_el.child(abs(r).child(
                            canvas(|_, _, _| {}, |bounds, _, window, _| ui::paint_keyboard(window, bounds)).size_full(),
                        ));
                    }
                    _ => {}
                }
            }
            for d in &layout.dividers {
                tray_el = tray_el.child(abs(d.relative_to(tray)).bg(rgb(p().divider)));
            }
            root = root.child(tray_el);
        }

        // ---- the floating button
        {
            let fab = layout.fab;
            let open = self.tray_opened.is_some();
            let dragging = self.fab_press.as_ref().is_some_and(|p| p.moved)
                || self.gesture.as_ref().is_some_and(|g| g.fab.is_some() && g.moved > 8.0);
            root = root.child(
                abs(fab)
                    .rounded_full()
                    .bg(rgb(p().fab))
                    .shadow_lg()
                    .when(dragging, |d| d.opacity(0.85))
                    .child(
                        canvas(
                            |_, _, _| {},
                            move |b, _, window, _| {
                                ui::paint_tool_button(window, b, open);
                            },
                        )
                        .size_full(),
                    ),
            );
        }

        // ---- toast
        if let Some((text, _)) = &self.toast {
            root = root.child(
                div()
                    .absolute()
                    .top(px(22.0))
                    .left(px(0.0))
                    .w(px(w))
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .px_4()
                            .py_2()
                            .rounded_full()
                            .bg(tint(p().ink_dark, 0xe6))
                            .text_size(px(14.0))
                            .text_color(rgb(p().paper))
                            .child(text.clone()),
                    ),
            );
        }

        // ---- the notebooks: a button at the top left, and the list when open
        root = root.child(self.render_send_button(w, h));
        // Omit the hit probe too, including while the tray is unfolding.
        if !layout.tray.is_some_and(|r| r.overlaps(NOTEBOOKS_BUTTON)) {
            root = root.child(self.render_notebooks_button());
        }
        if self.notebooks.is_some() {
            root = root.child(self.render_notebooks(h, cx));
        }

        // ---- the `:config` menu
        if self.config.is_some() {
            root = root.child(self.render_config(cx));
        }

        // ---- a nib-sized cursor that follows the hovering pen
        if let Some((x, y)) = self.pen_hover.filter(|_| self.window_active) {
            let tool = self.effective_tool();
            root = root.child(
                canvas(
                    |_, _, _| {},
                    move |_, _, window, _| match tool {
                        Tool::Eraser => ui::ring(window, x, y, ERASER_R, p().muted, 0.9),
                        Tool::Marker => ui::dot(window, x, y, 6.0, ink_color, 0.35),
                        _ => ui::dot(window, x, y, 1.8, ink_color, 0.9),
                    },
                )
                .absolute()
                .size_full(),
            );
        }

        // The notebook keeps the left of the window; the side panel, while out, the right.
        let Some(side) = self.render_side(cx) else { return root.into_any_element() };
        div()
            .relative()
            .size_full()
            .bg(rgb(p().paper))
            .child(div().absolute().left(px(0.0)).top(px(0.0)).w(px(w)).h_full().child(root))
            .child(side)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_finished_run_of_tools_reads_as_one_line() {
        assert_eq!(super::tool_summary(&["code_edit", "bash", "bash"]), "Edited code, ran 2 commands");
        assert_eq!(super::tool_summary(&["read", "code_read", "skill"]), "Read 2 files, using skill");
        let gap = super::Part::Space { height: 16.0 };
        let tool = || super::Part::Tool { name: "bash".into(), summary: String::new() };
        let parts = vec![tool(), gap.clone(), tool(), gap.clone(), super::Part::Text("done".into())];
        assert!(super::in_tool_run(&parts, 1));
        assert!(!super::in_tool_run(&parts, 3));
    }
    use super::*;

    #[test]
    fn tray_covers_menu_only_when_open_on_the_left() {
        let left = Layout::new(1024., 768., (52., 716.), true);
        assert!(left.tray.unwrap().overlaps(NOTEBOOKS_BUTTON));
        assert_eq!(left.revealed_tray(1.), left.tray);
        let start = left.revealed_tray(0.).unwrap();
        let end = left.tray.unwrap();
        assert!(start.h < end.h);
        assert!((start.y + start.h - end.y - end.h).abs() < 0.001);
        let right = Layout::new(1024., 768., (972., 716.), true);
        assert!(!right.tray.unwrap().overlaps(NOTEBOOKS_BUTTON));
        assert!(Layout::new(1024., 768., (52., 716.), false).revealed_tray(1.).is_none());
    }

    #[test]
    fn word_motions() {
        let t = "ls -la ~/code";
        assert_eq!(word_fwd(t, 0), Some(3)); // ls -> -
        assert_eq!(word_fwd(t, 3), Some(4)); // - -> la
        assert_eq!(word_fwd(t, 4), Some(7)); // la -> ~
        assert_eq!(word_back(t, 7), Some(4));
        assert_eq!(word_back(t, 0), None);
        assert_eq!(word_end(t, 0), 1);
        assert_eq!(word_end(t, 1), 3);
        assert_eq!(word_fwd("end", 0), None);
        assert_eq!(last_char("héllo"), 5);
        assert_eq!(next_char("héllo", 1), 3);
        assert_eq!(prev_char("héllo", 3), 1);
    }

    #[test]
    fn notebook_opens_at_the_composer_with_space_for_handwriting() {
        assert_eq!(opening_scroll(COLUMN_TOP - BLOCK_GAP, 0.0, 800.0), 0.0);
        assert_eq!(opening_scroll(4500.0, 0.0, 800.0), 4500.0 + BLOCK_GAP - 540.0);
        assert_eq!(opening_scroll(4500.0, 100.0, 800.0), 4600.0 + 2.0 * BLOCK_GAP - 540.0);
    }

    #[test]
    fn dictation_preserves_visible_lines_and_reveals_wrapped_overflow() {
        let scroll = 1000.0;
        let height = 750.0;
        for y in [scroll, scroll + 150.0, scroll + height - EDITOR_LH] {
            assert_eq!(transcript_scroll_target(scroll, height, y), None);
        }
        let below = scroll + height;
        assert_eq!(transcript_scroll_target(scroll, height, below), Some(scroll + 2.0 * EDITOR_LH));
        assert_eq!(transcript_scroll_target(scroll, height, 0.0), Some(0.0));
    }

    #[test]
    fn dictation_tags_become_runs() {
        let text = "so ‹1› here ↳“a passage” why? ‹x› ‹2";
        let runs = tag_runs(text, &font(sans()), p().ink);
        assert_eq!(runs.iter().map(|r| r.len).sum::<usize>(), text.len());
        let tagged: Vec<&str> = {
            let mut at = 0;
            runs.iter()
                .filter_map(|r| {
                    let piece = &text[at..at + r.len];
                    at += r.len;
                    r.background_color.is_some().then_some(piece)
                })
                .collect()
        };
        assert_eq!(tagged, vec!["‹1›", "↳“a passage”"]);
    }

    #[test]
    fn marks_split_runs() {
        let run = plain_run(10, font(mono()), p().ink);
        let out = mark_runs(vec![run], Some(2..6), Some(5..6));
        assert_eq!(out.iter().map(|r| r.len).collect::<Vec<_>>(), vec![2, 3, 1, 4]);
        assert!(out[1].background_color.is_some() && out[0].background_color.is_none());
        assert_eq!(out[2].color, hsla(p().paper));
    }
}

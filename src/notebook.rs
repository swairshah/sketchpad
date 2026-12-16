//! The notebook document: an endless sheet of paper holding the human's
//! typed messages, the agent's replies (markdown + sketches), agent-asked
//! figures, free ink anywhere, and checkpoints. Saved as JSON on every change
//! (debounced by the app), so it survives restarts like the agent does.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{
    ink::{self, Stroke},
    ops::Note,
    terminal::TermLine,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Part {
    /// Markdown, as streamed.
    Text(String),
    /// A hand-drawn figure inside the reply; coordinates are local to it.
    Sketch {
        strokes: Vec<Stroke>,
        labels: Vec<Note>,
        height: f32,
    },
    /// A tool the agent ran (shown as a quiet one-liner).
    Tool { name: String, summary: String },
    /// Room for handwriting the human put where the reply was about to continue.
    Space { height: f32 },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Block {
    User {
        text: String,
        /// "with 3 annotations" etc. when ink went along with the message.
        attachment: Option<String>,
        /// What this message comments on (a passage of an earlier message).
        #[serde(default)]
        quote: Option<String>,
        /// The agent request it went out as (to attach the ink caption later).
        #[serde(default)]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recap: Option<crate::timeline::Recap>,
    },
    Agent {
        parts: Vec<Part>,
        done: bool,
        #[serde(default)]
        error: Option<String>,
    },
    /// Room kept for handwriting, so the text that follows flows below it
    /// instead of over it.
    Space { height: f32 },
    /// Something an outside agent asked the human to draw on (`sketchpad ask`).
    Figure {
        prompt: String,
        from: String,
        image: Option<PathBuf>,
        width: u32,
        height: u32,
        open: bool,
    },
    /// An inline terminal (ctrl+`). `lines` is its transcript as last saved:
    /// while the shell runs the app draws the live screen; after a restart
    /// this is what stays on the page.
    Terminal {
        id: u64,
        lines: Vec<TermLine>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Checkpoint {
    pub block: usize,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    /// Marked by the agent (a milestone) rather than a plain turn.
    pub agent: bool,
}

/// One subskill on the tutor's skill map.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    /// 0 unaware .. 5 can teach it.
    pub level: u8,
    /// The tutor's few words on what earned the level or holds it back.
    #[serde(default)]
    pub note: String,
    /// The subskill being worked on now.
    #[serde(default)]
    pub focus: bool,
}

/// Where the human stands on what they are learning, as the tutor has placed them (its `skill_map`
/// tool). Shown in the side panel.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SkillMap {
    #[serde(default)]
    pub topic: String,
    pub skills: Vec<Skill>,
    /// The side panel was showing it when the notebook was saved.
    #[serde(default)]
    pub open: bool,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Notebook {
    pub blocks: Vec<Block>,
    /// Free ink on the page, in document coordinates (x: window px, y: from the top of the notebook).
    pub ink: Vec<Stroke>,
    /// Free text on the page (agent labels), document coordinates.
    pub notes: Vec<Note>,
    pub checkpoints: Vec<Checkpoint>,
    /// What's in the composer.
    pub draft: String,
    /// Ink ids the agent has already been told about.
    #[serde(default)]
    pub seen_ink: Vec<u64>,
    /// When each page stroke was drawn (unix seconds), by its origin id; ink
    /// drawn close together in time and space forms one drawing.
    #[serde(default)]
    pub ink_times: std::collections::HashMap<u64, f64>,
    /// 2: page ink/notes x is measured from the centre line (was window px).
    #[serde(default)]
    pub version: u32,
    /// The file open in the side panel's code editor, and the others opened before it (their ink and place).
    #[serde(default)]
    pub code: Option<crate::code::Saved>,
    #[serde(default)]
    pub code_files: Vec<crate::code::Saved>,
    #[serde(default)]
    pub skills: Option<SkillMap>,
    /// The agent conversation of this notebook ("root" for the first one), once the agent has made it.
    #[serde(default)]
    pub conversation: Option<String>,
    /// The file it is kept in among the notebooks (notebook-<time>.json) while another one is open.
    #[serde(default)]
    pub file: Option<String>,
}

/// A notebook in the list: its file, title, how many messages, when last changed.
pub struct Entry {
    pub file: String,
    pub title: String,
    pub messages: usize,
    pub modified: std::time::SystemTime,
}

/// What a notebook is about: its first message.
pub fn title_of(blocks: &[Block]) -> String {
    let first = blocks.iter().find_map(|b| match b {
        Block::User { text, .. } => text.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_owned),
        _ => None,
    });
    match first {
        Some(t) if t.chars().count() > 70 => format!("{}…", t.chars().take(68).collect::<String>().trim_end()),
        Some(t) => t,
        None => "Untitled".to_owned(),
    }
}

pub fn messages_in(blocks: &[Block]) -> usize {
    blocks.iter().filter(|b| matches!(b, Block::User { .. })).count()
}

/// The notebooks put away (not the one open), newest first.
pub fn list() -> Vec<Entry> {
    let Ok(dir) = std::fs::read_dir(data_dir()) else { return Vec::new() };
    let mut out: Vec<Entry> = dir
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().to_string_lossy().into_owned();
            if !(file.starts_with("notebook-") && file.ends_with(".json")) {
                return None;
            }
            let modified = e.metadata().and_then(|m| m.modified()).ok()?;
            // Only what the list needs: the blocks.
            #[derive(Deserialize)]
            struct Head {
                #[serde(default)]
                blocks: Vec<Block>,
            }
            let head: Head = serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()?;
            Some(Entry { file, title: title_of(&head.blocks), messages: messages_in(&head.blocks), modified })
        })
        .collect();
    out.sort_by(|a, b| b.modified.cmp(&a.modified));
    out
}

/// A name for a notebook being put away.
pub fn new_file_name() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    format!("notebook-{}.json", now / 1000)
}

/// The conversation so far as text, to seed the agent for a notebook from before each had its own.
pub fn transcript(blocks: &[Block]) -> String {
    let mut out = String::new();
    for b in blocks {
        match b {
            Block::User { text, quote, .. } => {
                if let Some(q) = quote {
                    out.push_str(&format!("Human (commenting on: {}):\n", q.lines().next().unwrap_or("")));
                } else {
                    out.push_str("Human:\n");
                }
                out.push_str(text.trim());
                out.push_str("\n\n");
            }
            Block::Agent { parts, .. } => {
                let text: Vec<&str> = parts.iter().filter_map(|p| if let Part::Text(t) = p { Some(t.as_str()) } else { None }).collect();
                if !text.is_empty() {
                    out.push_str("You:\n");
                    out.push_str(text.join("\n").trim());
                    out.push_str("\n\n");
                }
            }
            _ => {}
        }
    }
    // Keep the latest part if it is long.
    let max = 24_000;
    if out.len() > max {
        let mut cut = out.len() - max;
        while !out.is_char_boundary(cut) {
            cut += 1;
        }
        out = format!("[earlier part left out]\n{}", &out[cut..]);
    }
    format!(
        "You are continuing a notebook from before each notebook kept its own conversation. Its conversation so far, as \
         text (drawings and tool results are not included):\n\n{out}Continue from here when the human writes next."
    )
}

pub fn data_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home).join(".local/share/sketchpad")
}

pub fn path() -> PathBuf {
    data_dir().join("notebook.json")
}

impl Notebook {
    pub fn load(path: &Path) -> Self {
        let nb: Notebook = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let max_id = nb
            .ink
            .iter()
            .chain(nb.blocks.iter().flat_map(|b| match b {
                Block::Agent { parts, .. } => parts
                    .iter()
                    .flat_map(|p| match p {
                        Part::Sketch { strokes, .. } => strokes.iter().collect::<Vec<_>>(),
                        _ => Vec::new(),
                    })
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            }))
            .chain(nb.code.iter().chain(nb.code_files.iter()).flat_map(|c| c.ink.iter()))
            .map(|s| s.id.max(s.origin))
            .max()
            .unwrap_or(0);
        ink::reserve_ids(max_id);
        let mut nb = nb;
        nb.import_recaps(path);
        if nb.version < 2 {
            // Older notebooks stored x as window px of a full-width (1280 px) window.
            for s in &mut nb.ink {
                for p in &mut s.samples {
                    p.x -= 640.0;
                }
            }
            for n in &mut nb.notes {
                n.x -= 640.0;
            }
            nb.version = 2;
        }
        nb
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(tmp, path)
    }

    /// The agent block being written, if any.
    pub fn open_agent(&mut self) -> Option<&mut Vec<Part>> {
        match self.blocks.last_mut() {
            Some(Block::Agent { parts, done: false, .. }) => Some(parts),
            _ => None,
        }
    }
}

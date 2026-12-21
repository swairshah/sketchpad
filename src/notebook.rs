//! The notebook document: an endless sheet of paper holding the human's
//! typed messages, the agent's replies (markdown + sketches), agent-asked
//! figures, free ink anywhere, and checkpoints. Saved as JSON on every change
//! (debounced by the app), so it survives restarts like the agent does.

use std::{hash::{DefaultHasher, Hash, Hasher}, path::{Path, PathBuf}, time::SystemTime};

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
    /// Content activity survives copying between notebook.json and the archive.
    #[serde(default)]
    pub last_activity: Option<SystemTime>,
    /// How many turns the timeline was last written from (0: never, its stops came from the old per-reply checkpoints).
    #[serde(default)]
    pub timeline_turns: usize,
    /// The book open in this notebook's side panel (a pdf's path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub book: Option<String>,
    /// What the side panel showed when the notebook was last saved: "code", "book", "progress", or "closed".
    /// None: saved before notebooks kept their own panel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<String>,
    #[serde(skip)]
    pub(crate) content_hash: Option<u64>,
}

/// A notebook in the list: its file, title, how many messages, when last changed.
pub struct Entry {
    pub file: String,
    pub title: String,
    pub messages: usize,
    pub modified: SystemTime,
    pub open: bool,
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

/// Include the live notebook at its normal position, even before its first save.
pub fn list(open: &Notebook) -> Vec<Entry> {
    list_in(&data_dir(), open)
}

fn list_in(dir: &Path, open: &Notebook) -> Vec<Entry> {
    let mut out: Vec<Entry> = std::fs::read_dir(dir).into_iter().flatten()
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().to_string_lossy().into_owned();
            if !(file.starts_with("notebook-") && file.ends_with(".json")) {
                return None;
            }
            if open.file.as_ref() == Some(&file) {
                return None;
            }
            // Only what the list needs: the blocks.
            #[derive(Deserialize)]
            struct Head {
                #[serde(default)]
                blocks: Vec<Block>,
                last_activity: Option<SystemTime>,
            }
            let head: Head = serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()?;
            let modified = head.last_activity.or_else(|| e.metadata().ok()?.modified().ok())?;
            Some(Entry { file, title: title_of(&head.blocks), messages: messages_in(&head.blocks), modified, open: false })
        })
        .collect();
    out.push(Entry {
        file: open.file.clone().unwrap_or_default(),
        title: title_of(&open.blocks),
        messages: messages_in(&open.blocks),
        modified: open.last_activity.unwrap_or_else(SystemTime::now),
        open: true,
    });
    out.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.file.cmp(&b.file)));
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
        // Migrate old files once, before any automatic save changes their mtime.
        nb.last_activity = nb.last_activity.or_else(|| path.metadata().ok()?.modified().ok());
        nb.content_hash = Some(nb.content_hash());
        nb
    }

    // Session IDs, side-panel state and editor navigation can all change on a
    // read-only visit. Compare just the notebook content at save/list time.
    fn content_hash(&self) -> u64 {
        let mut h = DefaultHasher::new();
        let content = (&self.blocks, &self.ink, &self.notes, &self.checkpoints, &self.draft,
                       self.skills.as_ref().map(|m| (&m.topic, &m.skills)));
        serde_json::to_vec(&content).expect("serializable notebook content").hash(&mut h);
        h.finish()
    }

    pub fn update_activity(&mut self) {
        let hash = self.content_hash();
        if self.content_hash != Some(hash) {
            self.last_activity = Some(SystemTime::now());
            self.content_hash = Some(hash);
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn visiting_and_resaving_does_not_promote_an_old_notebook() {
        let dir = std::env::temp_dir().join(format!("sketchpad-order-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("notebook-old.json");
        let new = dir.join("notebook-new.json");
        let mut nb = Notebook { version: 2, draft: "original".into(), ..Notebook::default() };
        nb.save(&old).unwrap();
        // Older versions only had file modification times.
        let modified = UNIX_EPOCH + Duration::from_secs(1000);
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(modified).unwrap();
        nb.last_activity = Some(modified + Duration::from_secs(100));
        nb.save(&new).unwrap();

        let mut opened = Notebook::load(&old);
        opened.file = Some("notebook-old.json".into());
        opened.conversation = Some("session".into());
        opened.update_activity();
        opened.save(&old).unwrap();
        let entries = list_in(&dir, &opened);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].file, "notebook-new.json");
        assert!(entries[1].open);
        assert_eq!(entries[1].modified, modified);

        let mut newer = Notebook::load(&new);
        newer.file = Some("notebook-new.json".into());
        assert_eq!(list_in(&dir, &newer)[1].modified, modified);
        opened.draft.push_str(" edited");
        opened.update_activity();
        assert!(list_in(&dir, &opened)[0].open);
        opened.save(&old).unwrap();
        assert_eq!(list_in(&dir, &newer)[0].file, "notebook-old.json");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

//! Only noteworthy exchanges get a rail stop. Store the recap with the user block so
//! editing other blocks or queuing a second question cannot move it.
use crate::notebook::{Block, Notebook};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, path::Path};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    // Read old per-turn summaries without displaying them.
    Summary,
    Concept,
    Breakthrough,
    Milestone,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Summary => "SUMMARY",
            Self::Concept => "EXPLAINED",
            Self::Breakthrough => "BREAKTHROUGH",
            Self::Milestone => "MILESTONE",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Recap {
    pub kind: Kind,
    pub title: String,
    pub summary: String,
}

fn compact(text: &str, limit: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= limit {
        return text;
    }
    let prefix: String = text.chars().take(limit - 1).collect();
    format!(
        "{}…",
        prefix.rsplit_once(' ').map_or(prefix.as_str(), |(s, _)| s)
    )
}

impl Recap {
    fn clean(mut self) -> Option<Self> {
        self.title = compact(&self.title, 64);
        self.summary = compact(&self.summary, 165);
        if self.title.is_empty()
            || self.summary.is_empty()
            || [&self.title, &self.summary]
                .iter()
                .any(|s| s.to_lowercase().contains("[mark "))
        {
            return None;
        }
        Some(self)
    }
}

impl Notebook {
    // Optional local import for notebooks created before timeline summaries.
    pub fn import_recaps(&mut self, path: &Path) {
        let Some(dir) = path.parent() else { return };
        let Ok(data) = std::fs::read(dir.join("timeline-import.json")) else {
            return;
        };
        let Ok(entries) = serde_json::from_slice::<HashMap<String, Recap>>(&data) else {
            return;
        };
        for block in &mut self.blocks {
            if let Block::User {
                request_id: Some(id),
                recap,
                ..
            } = block
            {
                if recap.is_none() {
                    *recap = entries.get(id).cloned().and_then(Recap::clean);
                }
            }
        }
    }

    pub fn record_recap(&mut self, id: &str, entry: Recap) -> bool {
        let Some(entry) = entry.clean() else {
            return false;
        };
        for block in self.blocks.iter_mut().rev() {
            if let Block::User {
                request_id: Some(key),
                recap,
                ..
            } = block
            {
                if key == id {
                    *recap = Some(entry);
                    return true;
                }
            }
        }
        false
    }

    pub fn timeline(&self) -> Vec<(usize, Recap)> {
        let mut marks = Vec::new();
        let mut legacy_turn = None;
        for (i, block) in self.blocks.iter().enumerate() {
            match block {
                Block::User { recap, .. } => {
                    legacy_turn = Some(i);
                    if let Some(entry) = recap.as_ref().filter(|r| r.kind != Kind::Summary) {
                        marks.push((i, entry.clone()));
                        legacy_turn = None;
                    }
                }
                Block::Figure { .. } => legacy_turn = None,
                _ => {}
            }
            // Preserve explicit bookmarks from before structured recaps.
            if let Some(turn) = legacy_turn {
                if let Some(c) = self.checkpoints.iter().find(|c| c.block == i && c.agent) {
                    marks.push((
                        turn,
                        Recap {
                            kind: Kind::Milestone,
                            title: compact(&c.title, 64),
                            summary: compact(&c.summary, 165),
                        },
                    ));
                    legacy_turn = None;
                }
            }
        }
        marks
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notebook::Checkpoint;
    use serde_json::json;

    fn turn(id: &str) -> Block {
        serde_json::from_value(json!({"User":{"text":"[mark 1] [mark 2]", "attachment":"circled Leonardo de Moura", "request_id":id}})).unwrap()
    }

    #[test]
    fn import_keeps_newer_recaps_and_ignores_unrelated_requests() {
        let dir = std::env::temp_dir().join(format!("sketchpad-timeline-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("notebook.json");
        let mut nb = Notebook::default();
        nb.version = 2;
        nb.blocks = vec![turn("a"), turn("b")];
        nb.save(&path).unwrap();
        std::fs::write(
            dir.join("timeline-import.json"),
            json!({
                "a":{"kind":"concept","title":"First topic","summary":"A short explanation."},
                "other":{"kind":"summary","title":"Unrelated","summary":"A different turn."}
            })
            .to_string(),
        )
        .unwrap();
        let mut loaded = Notebook::load(&path);
        assert_eq!(loaded.timeline()[0].1.kind, Kind::Concept);
        assert_eq!(loaded.timeline().len(), 1);
        assert!(loaded.record_recap(
            "a",
            Recap {
                kind: Kind::Milestone,
                title: "Newer".into(),
                summary: "Revised summary.".into()
            }
        ));
        loaded.save(&path).unwrap();
        assert_eq!(Notebook::load(&path).timeline()[0].1.title, "Newer");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn late_recap_stays_with_its_turn_and_survives_save() {
        let mut nb = Notebook::default();
        nb.blocks = vec![turn("first"), turn("second")];
        let entry = Recap {
            kind: Kind::Breakthrough,
            title: "Reading a proof".into(),
            summary: "You identified the proposition a proof inhabits.".into(),
        };
        assert!(!nb.record_recap("missing", entry.clone()));
        assert!(nb.record_recap("first", entry.clone()));
        assert!(nb.record_recap("first", entry));
        let restored: Notebook = serde_json::from_slice(&serde_json::to_vec(&nb).unwrap()).unwrap();
        let marks = restored.timeline();
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].0, 0);
        assert_eq!(marks[0].1.kind, Kind::Breakthrough);
    }

    #[test]
    fn older_checkpoint_shares_one_stop_with_the_question() {
        let mut nb = Notebook::default();
        nb.blocks = vec![
            turn("old"),
            Block::Agent {
                parts: vec![],
                done: true,
                error: None,
            },
        ];
        nb.checkpoints.push(Checkpoint {
            block: 1,
            agent: true,
            title: "A useful result".into(),
            summary: "Keep this explanation.".into(),
        });
        let marks = nb.timeline();
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].0, 0);
        assert_eq!(marks[0].1.kind, Kind::Milestone);
        assert_eq!(marks[0].1.summary, "Keep this explanation.");
    }

    #[test]
    fn side_questions_and_unmarked_turns_stay_off_the_rail() {
        let mut nb = Notebook::default();
        nb.blocks = vec![turn("main"), turn("aside"), turn("unmarked")];
        assert!(nb.timeline().is_empty());
        let summary = Recap {
            kind: Kind::Summary,
            title: "Lean’s creator".into(),
            summary: "Leonardo de Moura created Lean.".into(),
        };
        assert!(nb.record_recap("aside", summary));
        assert!(nb.timeline().is_empty());
        assert!(nb.record_recap(
            "main",
            Recap {
                kind: Kind::Concept,
                title: "How Lean checks proofs".into(),
                summary: "The proof must have the type of the claim.".into(),
            }
        ));
        let saved = serde_json::to_vec(&nb).unwrap();
        let restored: Notebook = serde_json::from_slice(&saved).unwrap();
        let marks = restored.timeline();
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].1.title, "How Lean checks proofs");
        assert_eq!(restored.blocks.len(), 3);
    }

    #[test]
    fn reject_raw_marks_and_bound_titles() {
        assert!(
            Recap {
                kind: Kind::Concept,
                title: "[mark 1]".into(),
                summary: String::new()
            }
            .clean()
            .is_none()
        );
        assert!(compact(&"é".repeat(95), 64).chars().count() <= 64);
    }
}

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

/// About how many stops a conversation of `turns` turns gets: most turns while it is short (10 turns: 6),
/// then slowly more as it grows, each standing for a longer stretch (30: 13, 100: 20, 1000: 53).
pub fn stops_for(turns: usize) -> usize {
    if turns <= 10 {
        (turns * 6).div_ceil(10).max(1)
    } else {
        (6.0 + 1.5 * ((turns - 10) as f32).sqrt()).round() as usize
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

    /// The conversation's turns for the timeline writer: (number from 1, the human's words, the reply's text),
    /// each cut so the whole stays near `budget` characters however long the conversation is.
    pub fn timeline_turns(&self, budget: usize) -> Vec<(usize, String, String)> {
        let mut turns: Vec<(String, String)> = Vec::new();
        for block in &self.blocks {
            match block {
                Block::User { text, attachment, quote, .. } => {
                    let mut human = text.clone();
                    if let Some(q) = quote {
                        human = format!("(about \"{}\") {human}", compact(q, 120));
                    }
                    if let Some(a) = attachment {
                        human.push_str(&format!(" [pen: {a}]"));
                    }
                    turns.push((human, String::new()));
                }
                Block::Agent { parts, .. } => {
                    if let Some((_, reply)) = turns.last_mut() {
                        for part in parts {
                            if let crate::notebook::Part::Text(t) = part {
                                reply.push_str(t);
                                reply.push('\n');
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        let each = (budget / turns.len().max(1)).clamp(160, 4000);
        turns
            .into_iter()
            .enumerate()
            .map(|(i, (h, r))| (i + 1, compact(&h, each * 2 / 5), compact(&r, each * 3 / 5)))
            .collect()
    }

    /// Replace every recap with the timeline writer's stops (turn numbers from 1, as `timeline_turns` gave them).
    pub fn set_timeline(&mut self, entries: Vec<(usize, Recap)>, turns: usize) {
        let entries: HashMap<usize, Recap> = entries.into_iter().filter_map(|(n, r)| Some((n, r.clean()?))).collect();
        let mut n = 0;
        for block in &mut self.blocks {
            if let Block::User { recap, .. } = block {
                n += 1;
                *recap = entries.get(&n).cloned();
            }
        }
        self.timeline_turns = turns;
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
            if let Some(turn) = legacy_turn.filter(|_| self.timeline_turns == 0) {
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
    fn stops_grow_with_the_conversation_but_slower_than_it() {
        assert_eq!(stops_for(1), 1);
        assert_eq!(stops_for(10), 6);
        assert_eq!(stops_for(31), 13);
        assert!(stops_for(1000) > 40 && stops_for(1000) < 70);
    }

    #[test]
    fn a_rewritten_timeline_replaces_every_old_stop() {
        let mut nb = Notebook::default();
        nb.blocks = vec![turn("a"), turn("b"), turn("c")];
        nb.checkpoints.push(Checkpoint { block: 0, agent: true, title: "Old bookmark".into(), summary: "From before.".into() });
        let old = Recap { kind: Kind::Milestone, title: "Old".into(), summary: "Stale.".into() };
        assert!(nb.record_recap("a", old));
        assert_eq!(nb.timeline_turns(10_000).len(), 3);
        let stop = |t: &str| Recap { kind: Kind::Concept, title: t.into(), summary: "Takeaway.".into() };
        nb.set_timeline(vec![(2, stop("Second")), (3, stop("Third")), (9, stop("Nowhere"))], 3);
        let titles: Vec<_> = nb.timeline().into_iter().map(|(i, r)| (i, r.title)).collect();
        assert_eq!(titles, vec![(1, "Second".to_owned()), (2, "Third".to_owned())]);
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

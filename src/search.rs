//! `/` in the notebook: find text anywhere in the conversation. Pure logic: the matches in a list of texts,
//! and a one-line snippet around each; the notebook shows them and moves there.

/// One match: which text (index into the list searched), and its byte range there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hit {
    pub at: usize,
    pub start: usize,
    pub end: usize,
}

/// At most this many matches are kept (the list says "500+").
pub const LIMIT: usize = 500;

/// Every match of `query` in `texts`, in order. Smartcase: case-blind unless the query has a capital.
/// Whitespace in the query matches any run of whitespace.
pub fn find(texts: &[&str], query: &str) -> Vec<Hit> {
    let words: Vec<&str> = query.split_whitespace().collect();
    if words.is_empty() {
        return Vec::new();
    }
    let exact = query.chars().any(char::is_uppercase);
    let mut hits = Vec::new();
    for (at, text) in texts.iter().enumerate() {
        let mut from = 0;
        while from < text.len() {
            let Some((start, end)) = text[from..]
                .char_indices()
                .find_map(|(i, _)| matches_at(&text[from + i..], &words, exact).map(|n| (from + i, from + i + n)))
            else {
                break;
            };
            hits.push(Hit { at, start, end });
            if hits.len() >= LIMIT {
                return hits;
            }
            from = end.max(start + 1);
            while !text.is_char_boundary(from) {
                from += 1;
            }
        }
    }
    hits
}

/// If `text` starts with the words (separated by any whitespace), how many bytes they take.
fn matches_at(text: &str, words: &[&str], exact: bool) -> Option<usize> {
    let mut i = 0;
    for (k, word) in words.iter().enumerate() {
        if k > 0 {
            let gap = text[i..].len() - text[i..].trim_start().len();
            if gap == 0 {
                return None;
            }
            i += gap;
        }
        let mut chars = text[i..].char_indices();
        for w in word.chars() {
            let (_, c) = chars.next()?;
            let same = if exact { c == w } else { c == w || c.to_lowercase().eq(w.to_lowercase()) };
            if !same {
                return None;
            }
        }
        i += chars.next().map_or(text[i..].len(), |(j, _)| j);
    }
    Some(i)
}

/// A single line around a match: (the line, the match's byte range in it). About `before` chars of lead-in
/// and as much after as fits `width` chars, cut at word boundaries, with "…" where it was cut.
pub fn snippet(text: &str, start: usize, end: usize, before: usize, width: usize) -> (String, std::ops::Range<usize>) {
    let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let head: Vec<char> = text[..start].chars().collect();
    let mut lead: String = head[head.len().saturating_sub(before)..].iter().collect();
    if lead.chars().count() < head.len() {
        lead = lead.split_once(' ').map_or(lead.clone(), |(_, r)| r.to_owned());
        lead = format!("…{}", flat(&lead).trim_start());
    } else {
        lead = flat(&lead).trim_start().to_owned();
    }
    if text[..start].ends_with(char::is_whitespace) && !lead.is_empty() {
        lead.push(' ');
    }
    let hit = flat(&text[start..end]);
    let room = width.saturating_sub(lead.chars().count() + hit.chars().count());
    let rest: String = text[end..].chars().take(room + 1).collect();
    let mut tail = if text[end..].starts_with(char::is_whitespace) { " ".to_owned() } else { String::new() };
    tail.push_str(&flat(&rest));
    if text[end..].chars().count() > room {
        let cut: String = tail.chars().take(room).collect();
        tail = format!("{}…", cut.rsplit_once(' ').map_or(cut.as_str(), |(l, _)| l));
    }
    let from = lead.len();
    (format!("{lead}{hit}{tail}"), from..from + hit.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smartcase_and_loose_whitespace() {
        let texts = ["The latch guard unlocks.", "A LatchGuard\nlocks", "latch\n  guard"];
        let hits = find(&texts, "latch guard");
        assert_eq!(hits.iter().map(|h| h.at).collect::<Vec<_>>(), vec![0, 2]);
        assert_eq!(&texts[2][hits[1].start..hits[1].end], "latch\n  guard");
        assert_eq!(find(&texts, "latch").len(), 3);
        assert_eq!(find(&texts, "Latch").len(), 1);
        assert!(find(&texts, "  ").is_empty());
        // several in one text, and non-ASCII around them
        assert_eq!(find(&["é a é a"], "a").len(), 2);
    }

    #[test]
    fn snippet_keeps_the_match_in_view() {
        let text = "One two three four five six seven eight nine ten eleven twelve";
        let start = text.find("seven").unwrap();
        let (line, r) = snippet(text, start, start + 5, 12, 30);
        assert_eq!(&line[r.clone()], "seven");
        assert!(line.starts_with('…') && line.ends_with('…'), "{line}");
        assert!(line.chars().count() <= 32, "{line}");
        let (line, r) = snippet("short one", 0, 5, 12, 30);
        assert_eq!((line.as_str(), r), ("short one", 0..5));
    }
}

//! Tab completion for the `:` command lines (the composer's, the code editor's, the side panel's).
//!
//! Tab puts in the first command (or path) that fits what is typed; tab again goes to the next, shift+tab
//! back. A path that fits only one folder goes in with its `/`, so the next tab lists inside it.

use std::path::{Path, PathBuf};

/// What a command takes after its name.
#[derive(Clone, Copy)]
pub enum Arg {
    None,
    /// A path: folders, and files with one of these extensions (any file when empty).
    Path(&'static [&'static str]),
    /// One of these words.
    Words(&'static [&'static str]),
    /// One of these words, or a path as `Path`.
    WordsOrPath(&'static [&'static str], &'static [&'static str]),
}

pub struct Cmd {
    pub name: &'static str,
    pub arg: Arg,
}

const fn c(name: &'static str) -> Cmd {
    Cmd { name, arg: Arg::None }
}

const fn path(name: &'static str, ext: &'static [&'static str]) -> Cmd {
    Cmd { name, arg: Arg::Path(ext) }
}

const PDF: &[&str] = &["pdf"];
/// `:book` takes a PDF, or how its pages look.
const BOOK: Cmd = Cmd { name: "book", arg: Arg::WordsOrPath(&["auto", "dark", "light", "notrim", "trim", "zoom"], PDF) };
const ANY: &[&str] = &[];

/// The composer's commands (see `Pad::ex_command` and vim's own).
pub const NOTEBOOK: &[Cmd] = &[
    c("auto"),
    BOOK,
    c("clear"),
    path("code", ANY),
    c("config"),
    c("dark"),
    path("edit", ANY),
    c("fingers"),
    c("inkclear"),
    c("light"),
    c("list"),
    c("new"),
    c("progress"),
    c("q"),
    path("read", PDF),
    c("send"),
    c("side"),
    c("stop"),
    c("theme"),
    c("top"),
    c("w"),
];

/// The code editor's (see `Pad::code_command`).
pub const CODE: &[Cmd] = &[
    BOOK,
    path("e", ANY),
    path("edit", ANY),
    c("inkclear"),
    c("list"),
    c("new"),
    c("noh"),
    c("progress"),
    c("q"),
    c("qa"),
    Cmd { name: "set", arg: Arg::Words(&["ts=4", "ts=2", "sw=4", "sw=2", "noet"]) },
    c("w"),
    c("wq"),
];

/// The side panel's (see `Pad::side_key`).
pub const SIDE: &[Cmd] = &[BOOK, c("code"), c("list"), c("progress"), c("q"), c("qa")];

/// Tab presses in a row on one command line: the lines they go through, and which is in.
pub struct Cycle {
    pub items: Vec<String>,
    pub at: usize,
}

impl Cycle {
    /// What each choice shows in the list: the command, or the last part of the path.
    pub fn labels(&self) -> Vec<String> {
        self.items.iter().map(|i| label(i)).collect()
    }
}

fn label(line: &str) -> String {
    let Some((_, arg)) = line.split_once(' ') else { return line.to_owned() };
    let trimmed = arg.trim_end_matches('/');
    let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
    if arg.ends_with('/') { format!("{name}/") } else { name.to_owned() }
}

/// Tab (or shift+tab, `back`) on a command line: the next completion goes into `line`. `dir` is where
/// relative paths start.
pub fn tab(line: &mut String, cycle: &mut Option<Cycle>, cmds: &[Cmd], dir: &Path, back: bool) {
    if let Some(c) = cycle.as_mut().filter(|c| c.items.get(c.at) == Some(line)) {
        let n = c.items.len();
        c.at = if back { (c.at + n - 1) % n } else { (c.at + 1) % n };
        *line = c.items[c.at].clone();
        return;
    }
    let items = candidates(line, cmds, dir);
    if items.is_empty() {
        *cycle = None;
        return;
    }
    let at = if back { items.len() - 1 } else { 0 };
    *line = items[at].clone();
    // Only one: the next tab starts again from it (into the folder it named, say).
    *cycle = (items.len() > 1).then_some(Cycle { items, at });
}

/// Every line `line` could complete to.
pub fn candidates(line: &str, cmds: &[Cmd], dir: &Path) -> Vec<String> {
    let line = line.trim_start();
    let Some((name, rest)) = line.split_once(' ') else {
        let mut out: Vec<String> = cmds
            .iter()
            .filter(|c| c.name.starts_with(line))
            .map(|c| if matches!(c.arg, Arg::None) { c.name.to_owned() } else { format!("{} ", c.name) })
            .collect();
        out.dedup();
        return out;
    };
    let Some(cmd) = cmds.iter().find(|c| c.name == name) else { return Vec::new() };
    let rest = rest.trim_start();
    match cmd.arg {
        Arg::None => Vec::new(),
        Arg::Words(words) => words.iter().filter(|w| w.starts_with(rest)).map(|w| format!("{name} {w}")).collect(),
        Arg::Path(ext) => paths(rest, ext, dir).into_iter().map(|p| format!("{name} {p}")).collect(),
        Arg::WordsOrPath(words, ext) => {
            // words first (only before anything that looks like a path)
            let mut out: Vec<String> = if rest.contains('/') || rest.starts_with('~') || rest.starts_with('.') {
                Vec::new()
            } else {
                words.iter().filter(|w| w.starts_with(rest)).map(|w| format!("{name} {w}")).collect()
            };
            out.extend(paths(rest, ext, dir).into_iter().map(|p| format!("{name} {p}")));
            out
        }
    }
}

fn expand(typed: &str, dir: &Path) -> PathBuf {
    let home = || PathBuf::from(std::env::var("HOME").unwrap_or_default());
    if typed == "~" {
        home()
    } else if let Some(rest) = typed.strip_prefix("~/") {
        home().join(rest)
    } else if typed.starts_with('/') {
        PathBuf::from(typed)
    } else {
        dir.join(typed)
    }
}

/// Paths that `typed` could complete to, written as it was (`~/` stays `~/`): folders (with their `/`)
/// first, then files with one of the extensions. Hidden ones only when asked for with a `.`. Case
/// matters only when the typed name has a capital in it.
fn paths(typed: &str, ext: &[&str], dir: &Path) -> Vec<String> {
    let (head, prefix) = match typed.rfind('/') {
        Some(i) => (&typed[..=i], &typed[i + 1..]),
        None if typed == "~" => return vec!["~/".to_owned()],
        None => ("", typed),
    };
    let base = if head.is_empty() { dir.to_path_buf() } else { expand(head, dir) };
    let Ok(entries) = std::fs::read_dir(&base) else { return Vec::new() };
    let smart = prefix.chars().any(char::is_uppercase);
    let fits = |name: &str| if smart { name.starts_with(prefix) } else { name.to_lowercase().starts_with(&prefix.to_lowercase()) };
    let mut found: Vec<(bool, String)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') && !prefix.starts_with('.') || !fits(&name) {
                return None;
            }
            // through symlinks: a link to a folder is a folder
            let is_dir = std::fs::metadata(e.path()).is_ok_and(|m| m.is_dir());
            let wanted = is_dir
                || ext.is_empty()
                || Path::new(&name).extension().and_then(|x| x.to_str()).is_some_and(|x| ext.iter().any(|w| w.eq_ignore_ascii_case(x)));
            wanted.then(|| (is_dir, if is_dir { format!("{head}{name}/") } else { format!("{head}{name}") }))
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase())));
    found.into_iter().map(|(_, p)| p).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_complete_and_cycle() {
        let dir = std::env::temp_dir();
        let mut line = "b".to_owned();
        let mut cycle = None;
        tab(&mut line, &mut cycle, SIDE, &dir, false);
        assert_eq!(line, "book ");
        let mut line = "pr".to_owned();
        tab(&mut line, &mut cycle, NOTEBOOK, &dir, false);
        assert_eq!(line, "progress");
        let mut line = "l".to_owned();
        tab(&mut line, &mut cycle, NOTEBOOK, &dir, false);
        assert_eq!(line, "light");
        tab(&mut line, &mut cycle, NOTEBOOK, &dir, false);
        assert_eq!(line, "list");
        tab(&mut line, &mut cycle, NOTEBOOK, &dir, false);
        assert_eq!(line, "light");
        tab(&mut line, &mut cycle, NOTEBOOK, &dir, true);
        assert_eq!(line, "list");
        assert_eq!(cycle.as_ref().unwrap().labels(), ["light", "list"]);
        assert_eq!(candidates("book d", SIDE, &dir)[0], "book dark");
    }

    #[test]
    fn paths_complete_folders_then_matching_files() {
        let dir = std::env::temp_dir().join(format!("sketchpad-complete-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Downloads/sub")).unwrap();
        std::fs::create_dir_all(dir.join("Documents")).unwrap();
        for f in ["Downloads/Elixir in Action.pdf", "Downloads/notes.txt", "Downloads/b.PDF", "Downloads/.hidden.pdf"] {
            std::fs::write(dir.join(f), b"").unwrap();
        }
        let mut cycle = None;
        let mut line = "book Dow".to_owned();
        tab(&mut line, &mut cycle, SIDE, &dir, false);
        assert_eq!(line, "book Downloads/");
        tab(&mut line, &mut cycle, SIDE, &dir, false);
        assert_eq!(line, "book Downloads/sub/");
        assert_eq!(cycle.as_ref().unwrap().labels(), ["sub/", "b.PDF", "Elixir in Action.pdf"]);
        tab(&mut line, &mut cycle, SIDE, &dir, false);
        assert_eq!(line, "book Downloads/b.PDF");
        // any file for the code editor, and a case-sensitive match when the prefix has a capital
        assert_eq!(candidates("e Downloads/n", CODE, &dir), ["e Downloads/notes.txt"]);
        assert!(candidates("book Downloads/e", SIDE, &dir).len() == 1);
        assert!(candidates("book Downloads/E", SIDE, &dir).len() == 1);
        assert!(candidates("book Downloads/x", SIDE, &dir).is_empty());
        assert_eq!(candidates("book Downloads/.", SIDE, &dir), ["book Downloads/.hidden.pdf"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn home_stays_written_as_a_tilde() {
        let home = std::env::var("HOME").unwrap();
        let some = std::fs::read_dir(&home).unwrap().flatten().find(|e| e.path().is_dir() && !e.file_name().to_string_lossy().starts_with('.'));
        if let Some(e) = some {
            let name = e.file_name().to_string_lossy().into_owned();
            let got = candidates(&format!("book ~/{name}"), SIDE, Path::new("/"));
            assert!(got.contains(&format!("book ~/{name}/")), "{got:?}");
        }
        assert_eq!(candidates("book ~", SIDE, Path::new("/")), ["book ~/"]);
    }
}

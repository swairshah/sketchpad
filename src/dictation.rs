//! Dictation that interleaves with annotating. The microphone is recorded for the whole session
//! (pw-record, raw 16 kHz mono, so the sample count is the clock); each annotation the human makes
//! meanwhile (a pen mark, a comment on a passage) cuts the audio there. The speech before the cut
//! is transcribed in the background by `voxtype transcribe`, one piece at a time, and the
//! annotation takes its place after it, so the transcript comes back already interleaved:
//!
//!   so this part ‹1› is what I don't get, ↳“An actor is…” why three? and then…

use std::{
    io::{Read, Write},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, Sender, channel},
    },
    thread,
    time::{Duration, Instant},
};

use crate::ui::Rect;

const RATE: usize = 16_000;
/// Bytes per second of raw s16 mono.
const BPS: usize = RATE * 2;
/// Shorter pieces of audio are not worth transcribing.
const MIN_SPEECH: usize = BPS * 3 / 10;
/// Strokes this close together are one mark.
const SAME_MARK: Duration = Duration::from_millis(1500);

/// One thing in the transcript, in order.
pub enum Item {
    Speech(usize),
    Mark(usize),
    Note { on: String, text: String },
}

/// A mark made while dictating: its number, what it's on, and where (document px), for the badge.
#[derive(Clone)]
pub struct Mark {
    pub n: usize,
    pub what: String,
    pub rect: Option<Rect>,
    /// Where it began (document px): its badge stays here as more strokes join it.
    pub at: Option<(f32, f32)>,
    last: Instant,
}

pub struct Session {
    child: Child,
    pcm: Arc<Mutex<Vec<u8>>>,
    /// Where the speech not yet sent for transcription starts (bytes).
    cut_at: usize,
    pub started: Instant,
    items: Vec<Item>,
    speech: Vec<Option<Result<String, String>>>,
    work: Sender<(usize, Vec<u8>)>,
    done: Receiver<(usize, Result<String, String>)>,
    pub marks: Vec<Mark>,
    stopped: bool,
}

impl Session {
    /// Start recording.
    pub fn start() -> Result<Self, String> {
        let mut child = Command::new("pw-record")
            .args(["--rate", "16000", "--channels", "1", "--format", "s16", "--raw", "-"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot record (pw-record): {e}"))?;
        let mut out = child.stdout.take().unwrap();
        let pcm = Arc::new(Mutex::new(Vec::with_capacity(BPS * 60)));
        let sink = pcm.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut first_chunk = true;
            while let Ok(n) = out.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock().unwrap().extend_from_slice(&buf[..n]);
                if first_chunk {
                    first_chunk = false;
                    crate::recording_cue::play();
                }
            }
        });
        // One worker, so pieces are transcribed in order and the model loads one at a time.
        let (work, jobs) = channel::<(usize, Vec<u8>)>();
        let (report, done) = channel();
        thread::spawn(move || {
            for (id, pcm) in jobs {
                let _ = report.send((id, transcribe(id, &pcm)));
            }
        });
        Ok(Self {
            child,
            pcm,
            cut_at: 0,
            started: Instant::now(),
            items: Vec::new(),
            speech: Vec::new(),
            work,
            done,
            marks: Vec::new(),
            stopped: false,
        })
    }

    /// Send the speech so far to be transcribed, as the next item.
    fn cut(&mut self) {
        let pcm = {
            let all = self.pcm.lock().unwrap();
            let end = all.len() & !1;
            let piece = all[self.cut_at.min(end)..end].to_vec();
            self.cut_at = end;
            piece
        };
        // Too short, or only silence (common between quick marks): nothing to transcribe.
        if pcm.len() < MIN_SPEECH || !voiced(&pcm) {
            return;
        }
        let id = self.speech.len();
        self.speech.push(None);
        self.items.push(Item::Speech(id));
        let _ = self.work.send((id, pcm));
    }

    /// The human drew: a new mark, or more of the one just made. Returns its number.
    pub fn mark(&mut self, what: String, rect: Option<Rect>) -> usize {
        if let (Some(Item::Mark(k)), Some(last)) = (self.items.last(), self.marks.last_mut()) {
            if *k + 1 == last.n && last.last.elapsed() < SAME_MARK {
                last.last = Instant::now();
                last.rect = match (last.rect, rect) {
                    (Some(a), Some(b)) => Some(union(a, b)),
                    (a, b) => a.or(b),
                };
                if !last.what.contains(&what) && last.what.len() < 400 {
                    last.what = format!("{}; {what}", last.what);
                }
                return last.n;
            }
        }
        self.cut();
        let n = self.marks.len() + 1;
        self.marks.push(Mark { n, what, rect, at: rect.map(|r| (r.x, r.y)), last: Instant::now() });
        self.items.push(Item::Mark(n - 1));
        n
    }

    /// The human typed a comment on a passage.
    pub fn note(&mut self, on: String, text: String) {
        self.cut();
        self.items.push(Item::Note { on, text });
    }

    pub fn notes(&self) -> usize {
        self.items.iter().filter(|i| matches!(i, Item::Note { .. })).count()
    }

    /// Stop recording; what was said last goes to be transcribed.
    pub fn stop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            // Let the last few milliseconds arrive before cutting.
            thread::sleep(Duration::from_millis(120));
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.cut();
        }
    }

    /// Take finished transcriptions.
    pub fn poll(&mut self) {
        while let Ok((id, text)) = self.done.try_recv() {
            if let Some(slot) = self.speech.get_mut(id) {
                *slot = Some(text);
            }
        }
    }

    /// Stopped and every piece transcribed.
    pub fn finished(&self) -> bool {
        self.stopped && self.speech.iter().all(Option::is_some)
    }

    /// The transcript with the annotations in their places, and the first error, if any.
    pub fn transcript(&self) -> (String, Option<String>) {
        let mut out = Vec::new();
        let mut error = None;
        for item in &self.items {
            match item {
                Item::Speech(id) => match self.speech.get(*id) {
                    Some(Some(Ok(t))) if !t.trim().is_empty() => out.push(t.trim().to_owned()),
                    Some(Some(Err(e))) => {
                        error.get_or_insert_with(|| e.clone());
                    }
                    _ => {}
                },
                Item::Mark(k) => out.push(mark_tag(self.marks[*k].n)),
                Item::Note { on, text } => out.push(format!("{NOTE}“{}” {}", short(on, 40), text.trim())),
            }
        }
        (out.join(" "), error)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Whether a piece has at least a fifth of a second of sound above the room's hush.
fn voiced(pcm: &[u8]) -> bool {
    const FRAME: usize = RATE / 50 * 2; // 20 ms
    let loud = pcm
        .chunks(FRAME)
        .filter(|f| {
            let n = (f.len() / 2).max(1) as f64;
            let sum: f64 = f.chunks_exact(2).map(|b| (i16::from_le_bytes([b[0], b[1]]) as f64).powi(2)).sum();
            (sum / n).sqrt() > 250.0 // about -42 dBFS
        })
        .count();
    loud >= 10
}

/// How a mark shows in the text: ‹1› (drawn as a small pill by the composer).
pub fn mark_tag(n: usize) -> String {
    format!("‹{n}›")
}

/// What starts a comment in the text: ↳“the passage” then what they typed.
pub const NOTE: char = '↳';

pub fn union(a: Rect, b: Rect) -> Rect {
    let (x0, y0) = (a.x.min(b.x), a.y.min(b.y));
    let (x1, y1) = ((a.x + a.w).max(b.x + b.w), (a.y + a.h).max(b.y + b.h));
    Rect::new(x0, y0, x1 - x0, y1 - y0)
}

pub fn short(text: &str, max: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() > max {
        format!("{}…", line.chars().take(max - 1).collect::<String>().trim_end())
    } else {
        line
    }
}

/// One piece of speech, through `voxtype transcribe` (it reads 16 kHz mono WAV).
fn transcribe(id: usize, pcm: &[u8]) -> Result<String, String> {
    let path = std::env::temp_dir().join(format!("sketchpad-dictation-{}-{id}.wav", std::process::id()));
    let mut wav = Vec::with_capacity(44 + pcm.len());
    let len = pcm.len() as u32;
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&(RATE as u32).to_le_bytes());
    wav.extend_from_slice(&(BPS as u32).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&len.to_le_bytes());
    wav.extend_from_slice(pcm);
    std::fs::File::create(&path).and_then(|mut f| f.write_all(&wav)).map_err(|e| format!("cannot write audio: {e}"))?;
    let out = Command::new("voxtype").arg("transcribe").arg(&path).stderr(Stdio::piped()).output();
    let _ = std::fs::remove_file(&path);
    match out {
        Err(_) => Err("Dictation needs voxtype (not found)".to_owned()),
        // voxtype reports progress on stdout too; the transcript is what follows "Processing …".
        Ok(o) if o.status.success() => {
            let out = String::from_utf8_lossy(&o.stdout).into_owned();
            let lines: Vec<&str> = out.lines().collect();
            let from = lines.iter().rposition(|l| l.starts_with("Processing ")).map_or(0, |i| i + 1);
            Ok(lines[from..]
                .iter()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty() && !l.contains('\u{1b}') && !l.starts_with("Loading ") && !l.starts_with("Audio format"))
                .collect::<Vec<_>>()
                .join(" "))
        }
        Ok(o) => Err(format!("voxtype could not transcribe: {}", String::from_utf8_lossy(&o.stderr).lines().last().unwrap_or("").trim())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_cuts_long_text() {
        assert_eq!(short("a  b\nc", 10), "a b c");
        assert_eq!(short("abcdefghijkl", 5), "abcd…");
    }
}

#[cfg(test)]
mod live {
    use super::*;

    /// Records from the real microphone: `cargo test -- --ignored live_session`.
    #[test]
    #[ignore]
    fn live_session() {
        let mut s = Session::start().expect("start");
        thread::sleep(Duration::from_millis(1500));
        s.mark("pen strokes over \"x\"".into(), None);
        thread::sleep(Duration::from_millis(1200));
        s.note("a passage".into(), "a typed comment".into());
        thread::sleep(Duration::from_millis(800));
        s.stop();
        let t0 = Instant::now();
        while !s.finished() && t0.elapsed() < Duration::from_secs(60) {
            s.poll();
            thread::sleep(Duration::from_millis(100));
        }
        let (text, err) = s.transcript();
        println!("pieces={} transcript={text:?} error={err:?} took={:?}", s.speech.len(), t0.elapsed());
        assert!(s.finished());
        assert!(text.contains("‹1›") && text.contains("↳“a passage” a typed comment") && !text.contains("Processing"));
    }
}

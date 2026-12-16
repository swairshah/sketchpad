use std::{
    io::Write,
    process::{Command, Stdio},
    thread,
};

// Hex 3.8.1, resources/audio/sounds/classic/start.wav (see assets/hex/LICENSE).
const CLASSIC_START: &[u8] = include_bytes!("../assets/hex/classic-start.wav");

pub fn play() {
    // The bundled WAV is stereo s16le with a 44-byte header. Apply Hex's
    // 0.5 linear gain to the samples, independently of the system mixer.
    thread::spawn(|| {
        let pcm: Vec<u8> = CLASSIC_START[44..]
            .chunks_exact(2)
            .flat_map(|b| (i16::from_le_bytes([b[0], b[1]]) / 2).to_le_bytes())
            .collect();
        if let Ok(mut player) = Command::new("pw-play")
            .args([
                "--rate",
                "44100",
                "--channels",
                "2",
                "--format",
                "s16",
                "--raw",
                "-",
            ])
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut input) = player.stdin.take() {
                let _ = input.write_all(&pcm);
            }
            let _ = player.wait();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classic_start_matches_playback_format() {
        assert_eq!(&CLASSIC_START[8..16], b"WAVEfmt ");
        assert_eq!(&CLASSIC_START[20..24], &[1, 0, 2, 0]); // PCM, stereo
        assert_eq!(&CLASSIC_START[24..28], &44100u32.to_le_bytes());
        assert_eq!(&CLASSIC_START[34..40], b"\x10\x00data");
        assert_eq!(
            &CLASSIC_START[40..44],
            &((CLASSIC_START.len() - 44) as u32).to_le_bytes()
        );
    }
}

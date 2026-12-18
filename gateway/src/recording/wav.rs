//! The mixer clock, not arrival time, indexes every WAV. Missing ticks and
//! pre-join/post-leave intervals are sparse zeroes in the finished file.
use super::Tick;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, BufWriter, Seek, SeekFrom, Write},
    path::Path,
};
use tokio::sync::mpsc;

#[derive(Serialize, Deserialize)]
struct Track {
    bytes: usize,
    next: u64,
    #[serde(skip)]
    writer: Option<BufWriter<File>>,
}
impl Track {
    fn length(&self) -> u64 {
        44 + self.next * self.bytes as u64
    }
    fn write(&mut self, path: &Path, seq: u64, pcm: &[u8]) -> io::Result<()> {
        if self.bytes != pcm.len() || seq < self.next {
            return Err(io::Error::other(
                "recording channel changed format or repeated",
            ));
        }
        if self.writer.is_none() {
            let mut options = File::options();
            options.write(true).create_new(self.next == 0);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut writer = BufWriter::with_capacity(64 * 1024, options.open(path)?);
            writer.seek(SeekFrom::Start(44 + seq * self.bytes as u64))?;
            self.writer = Some(writer);
        }
        let out = self.writer.as_mut().unwrap();
        if self.next != seq {
            out.seek(SeekFrom::Start(44 + seq * self.bytes as u64))?;
        }
        out.write_all(pcm)?;
        self.next = seq + 1;
        Ok(())
    }
    fn close(&mut self) -> io::Result<()> {
        if let Some(mut out) = self.writer.take() {
            out.flush()?;
        }
        Ok(())
    }
    fn finish(mut self, path: &Path, ticks: u64) -> io::Result<u64> {
        self.close()?;
        let data = u32::try_from(self.bytes as u64 * ticks).map_err(io::Error::other)?;
        let (channels, hz): (u16, u32) = if self.bytes == 320 {
            (1, 8000)
        } else {
            (2, 48000)
        };
        let mut file = File::options().write(true).open(path)?;
        let mut header = [0u8; 44];
        header[..4].copy_from_slice(b"RIFF");
        header[4..8].copy_from_slice(&(36 + data).to_le_bytes());
        header[8..16].copy_from_slice(b"WAVEfmt ");
        header[16..20].copy_from_slice(&16u32.to_le_bytes());
        header[20..22].copy_from_slice(&1u16.to_le_bytes());
        header[22..24].copy_from_slice(&channels.to_le_bytes());
        header[24..28].copy_from_slice(&hz.to_le_bytes());
        header[28..32].copy_from_slice(&(hz * u32::from(channels) * 2).to_le_bytes());
        header[32..34].copy_from_slice(&(channels * 2).to_le_bytes());
        header[34..36].copy_from_slice(&16u16.to_le_bytes());
        header[36..40].copy_from_slice(b"data");
        header[40..].copy_from_slice(&data.to_le_bytes());
        file.set_len(u64::from(data) + 44)?;
        file.write_all(&header)?;
        file.sync_all()?;
        Ok(u64::from(data) + 44)
    }
}

fn filename(member: u64) -> String {
    if member == 0 {
        "mix.wav".into()
    } else {
        format!("{member}.wav")
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Checkpoint {
    ticks: u64,
    skipped: u64,
    tracks: BTreeMap<u64, Track>,
}

impl Checkpoint {
    // Publish only after every track has reached the same checkpoint.
    // A process crash before rename leaves the preceding cursor intact.
    fn publish(&mut self, dir: &Path) -> io::Result<()> {
        for t in self.tracks.values_mut() {
            if let Some(out) = &mut t.writer {
                out.flush()?;
            }
        }
        let temp = dir.join(".next");
        let mut file = File::create_new(&temp)?;
        // Buffer the manifest to avoid per-field writes on shared volumes.
        file.write_all(&serde_json::to_vec(self)?)?;
        std::fs::rename(temp, dir.join(".cursor"))
    }

    fn restore(dir: &Path) -> io::Result<Self> {
        let cursor = dir.join(".cursor");
        if !cursor.symlink_metadata()?.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let state: Self = serde_json::from_slice(&std::fs::read(cursor)?)?;
        let empty = state.ticks == 0 && state.skipped == 0 && state.tracks.is_empty();
        if !empty
            && (state.ticks == 0
                || state.ticks > super::MAX_TICKS
                || state.skipped >= state.ticks
                || !state
                    .tracks
                    .get(&0)
                    .is_some_and(|t| t.bytes == 3840 && t.next == state.ticks))
        {
            return Err(io::Error::other("invalid recording checkpoint"));
        }
        // Validate all lengths before discarding any uncommitted tails.
        for (&id, track) in &state.tracks {
            let metadata = dir.join(filename(id)).symlink_metadata()?;
            if id > i64::MAX as u64
                || !matches!(track.bytes, 320 | 3840)
                || !(1..=state.ticks).contains(&track.next)
                || !metadata.is_file()
                || metadata.len() < track.length()
            {
                return Err(io::Error::other("invalid recording track"));
            }
        }
        for (&id, track) in &state.tracks {
            File::options()
                .write(true)
                .open(dir.join(filename(id)))?
                .set_len(track.length())?;
        }
        match std::fs::remove_file(dir.join(".next")) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        Ok(state)
    }
}

pub(super) fn initialize(dir: &Path) -> io::Result<()> {
    Checkpoint::default().publish(dir)
}

pub(super) fn save(
    dir: &Path,
    mut rx: mpsc::Receiver<Tick>,
    resume: bool,
) -> io::Result<(Value, i64)> {
    let mut state = if resume {
        Checkpoint::restore(dir)?
    } else {
        Checkpoint::default()
    };
    // A fast mixer may be slightly ahead of the database wall clock.
    let mut correction = None;
    let mut published = state.ticks;
    while let Some(mut tick) = rx.blocking_recv() {
        tick.sequence +=
            *correction.get_or_insert_with(|| state.ticks.saturating_sub(tick.sequence));
        if tick.sequence < state.ticks {
            return Err(io::Error::other("bad recording clock"));
        }
        if tick.sequence >= super::MAX_TICKS {
            break;
        }
        state.skipped += tick.sequence - state.ticks;
        state.ticks = tick.sequence + 1;
        for (member, pcm) in tick.tracks {
            let path = dir.join(filename(member));
            // A new member's first write may have preceded a crash but
            // never reached the cursor. No audio from that tail is trusted.
            if resume && !state.tracks.contains_key(&member) {
                match std::fs::remove_file(&path) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                }
            }
            state
                .tracks
                .entry(member)
                .or_insert_with(|| Track {
                    bytes: pcm.len(),
                    next: 0,
                    writer: None,
                })
                .write(&path, tick.sequence, &pcm)?;
        }
        for track in state
            .tracks
            .values_mut()
            .filter(|t| t.next < state.ticks && t.writer.is_some())
        {
            track.close()?;
        }
        if published == 0 || state.ticks - published >= 10 {
            state.publish(dir)?;
            published = state.ticks;
        }
    }
    if state.ticks == 0 {
        return Err(io::Error::other("empty recording"));
    }
    if state.ticks != published {
        state.publish(dir)?;
    }
    let mut files = Vec::new();
    for (member, track) in state.tracks {
        let name = filename(member);
        let bytes = track.finish(&dir.join(&name), state.ticks)?;
        files.push(json!({"name":name,"bytes":bytes,"durationMs":state.ticks*20}));
    }
    Ok((Value::Array(files), state.skipped as i64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::Writer;
    use std::fs;

    struct Fixture(std::path::PathBuf);
    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("rtp-wav-{:032x}", rand::random::<u128>()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        fn save(&self, resume: bool, frames: &[u64]) -> io::Result<(Value, i64)> {
            let (tx, rx) = mpsc::channel(4);
            for &sequence in frames {
                tx.try_send(Tick {
                    sequence,
                    tracks: vec![(0, vec![7; 3840]), (42, vec![11; 320])],
                })
                .unwrap();
            }
            drop(tx);
            save(&self.0, rx, resume)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[tokio::test]
    async fn one_writer_per_directory_until_the_last_handle_closes() {
        let f = Fixture::new();
        let dir = &f.0;
        let lock = Writer::acquire(dir, "", true).await.unwrap();
        let queued = lock.clone();
        drop(lock);
        assert!(Writer::acquire(dir, "", false).await.is_err());
        drop(queued);
        assert!(Writer::acquire(dir, "", false).await.is_ok());
    }

    #[test]
    fn interrupted_checkpoint_loses_no_committed_audio_and_preserves_prior_drops() {
        let f = Fixture::new();
        f.save(false, &[0, 2]).unwrap();
        for name in ["mix.wav", "42.wav"] {
            File::options()
                .append(true)
                .open(f.0.join(name))
                .unwrap()
                .write_all(&[77; 211])
                .unwrap();
        }
        fs::write(f.0.join(".next"), b"partial").unwrap();
        let (files, skipped) = f.save(true, &[7, 8]).unwrap();
        assert_eq!(skipped, 5);
        assert_eq!(files.as_array().unwrap().len(), 2);
        for (name, bytes, value) in [("mix.wav", 3840, 7), ("42.wav", 320, 11)] {
            let wav = fs::read(f.0.join(name)).unwrap();
            assert_eq!(&wav[..4], b"RIFF");
            assert_eq!(wav.len(), 44 + 9 * bytes);
            assert!(wav[44..44 + bytes].iter().all(|&n| n == value));
            assert!(wav[44 + 3 * bytes..44 + 7 * bytes].iter().all(|&n| n == 0));
            assert!(wav[44 + 7 * bytes..].iter().all(|&n| n == value));
        }
    }

    #[test]
    fn recovering_before_the_first_mix_preserves_the_initial_gap() {
        let f = Fixture::new();
        initialize(&f.0).unwrap();
        assert_eq!(f.save(true, &[72, 73]).unwrap().1, 72);
    }

    #[test]
    fn corrupt_or_short_tracks_cannot_be_published_on_recovery() {
        let f = Fixture::new();
        f.save(false, &[0, 1]).unwrap();
        fs::write(f.0.join("42.wav"), b"short").unwrap();
        assert!(f.save(true, &[7]).is_err());
        fs::write(f.0.join(".cursor"), b"{").unwrap();
        assert!(f.save(true, &[]).is_err());
    }
}

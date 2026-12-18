use crate::{
    media::{SAMPLES, STEREO},
    rtp::Playout,
};

/// str0m delivers depacketized Opus in sequence order. The decoder runs
/// at the native bus rate. RTP timestamps always advance at 48 kHz.
pub(super) struct Opus<const N: usize = SAMPLES> {
    decoder: opus::Decoder,
    last: Option<(u16, u32)>,
}

impl<const N: usize> Opus<N> {
    pub fn settings() -> (u32, opus::Channels) {
        if N == STEREO {
            (48000, opus::Channels::Stereo)
        } else {
            (8000, opus::Channels::Mono)
        }
    }
    fn samples_per_channel() -> usize {
        if N == STEREO { 960 } else { SAMPLES }
    }
    pub fn new() -> Result<Self, opus::Error> {
        Ok(Self {
            decoder: opus::Decoder::new(Self::settings().0, Self::settings().1)?,
            last: None,
        })
    }

    pub fn receive(
        &mut self,
        queue: &mut Playout<N>,
        seq: u16,
        time: u32,
        data: &[u8],
        jitter: f64,
    ) {
        let mut pcm = [0; N];
        if data.is_empty() {
            return;
        }
        if let Some((previous, timestamp)) = self.last {
            let steps = seq.wrapping_sub(previous);
            // Only reconstruct short, timestamp-confirmed gaps. A pause
            // with no sequence gap may be discontinuous transmission.
            if (2..=3).contains(&steps) && time.wrapping_sub(timestamp) == u32::from(steps) * 960 {
                for offset in (1..steps).rev() {
                    // Only the immediately following packet can carry FEC.
                    // libopus uses its own concealment when no FEC is present.
                    let fec = offset == 1;
                    let next = if fec { data } else { &[] };
                    if self.decoder.decode(next, &mut pcm, fec).ok()
                        == Some(Self::samples_per_channel())
                    {
                        queue.insert(seq.wrapping_sub(offset), pcm, jitter);
                    }
                }
            }
        }
        if self.decoder.decode(data, &mut pcm, false).ok() == Some(Self::samples_per_channel()) {
            queue.insert(seq, pcm, jitter);
            self.last = Some((seq, time));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lost_opus_packet_is_decoded_before_the_next_packet_even_at_rollover() {
        let mut encoder =
            opus::Encoder::new(8000, opus::Channels::Mono, opus::Application::Voip).unwrap();
        let mut receiver = Opus::<SAMPLES>::new().unwrap();
        let mut reference = opus::Decoder::new(8000, opus::Channels::Mono).unwrap();
        let mut queue = Playout::default();
        let mut expected = Vec::new();
        for i in 0..4u32 {
            let pcm: [i16; SAMPLES] =
                std::array::from_fn(|n| ((n as f32 * 0.345).sin() * 6500.) as i16);
            let bytes = encoder.encode_vec(&pcm, 1275).unwrap();
            if i == 2 {
                continue;
            }
            let seq = 65533u16.wrapping_add(i as u16);
            receiver.receive(&mut queue, seq, (i * 960).wrapping_sub(2600), &bytes, 0.);
            let mut frame = [0; SAMPLES];
            if i == 3 {
                reference.decode(&bytes, &mut frame, true).unwrap();
                expected.push(frame);
            }
            reference.decode(&bytes, &mut frame, false).unwrap();
            expected.push(frame);
        }
        assert!(queue.tick().is_none() && queue.tick().is_none());
        for frame in expected {
            assert_eq!(queue.tick(), Some(frame));
        }
        assert!(queue.tick().is_none());
    }
}

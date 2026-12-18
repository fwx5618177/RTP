use crate::media::{Frame, SAMPLES};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Codec {
    Pcmu = 0,
    Pcma = 8,
}

impl Codec {
    pub fn decode(self, byte: u8) -> i16 {
        let x = byte
            ^ match self {
                Self::Pcmu => 0xff,
                Self::Pcma => 0x55,
            };
        let exp = (x >> 4) & 7;
        let frac = i32::from(x & 15);
        let value = match self {
            Self::Pcmu => 132 - ((132 + (frac << 3)) << exp),
            Self::Pcma if exp == 0 => (frac << 4) + 8,
            Self::Pcma => (264 + (frac << 4)) << (exp - 1),
        };
        (if x & 128 != 0 { value } else { -value }) as i16
    }

    pub fn encode(self, pcm: i16) -> u8 {
        let magnitude = i32::from(pcm).unsigned_abs();
        let (mask, value) = match self {
            Self::Pcmu => (
                if pcm < 0 { 0x7f } else { 0xff },
                (magnitude + 132).min(32767),
            ),
            Self::Pcma => (
                if pcm < 0 { 0x55 } else { 0xd5 },
                magnitude - u32::from(pcm < 0),
            ),
        };
        let exp = value.max(128).ilog2() - 7;
        let shift = if self == Self::Pcma {
            (exp + 3).max(4)
        } else {
            exp + 3
        };
        mask ^ ((exp << 4) | (value >> shift & 15)) as u8
    }
}

pub fn decode_frame(payload: &[u8], codec: Codec) -> Option<Frame> {
    let bytes: &[u8; SAMPLES] = payload.try_into().ok()?;
    Some(bytes.map(|b| codec.decode(b)))
}

/// RTP v2, exactly one 20 ms G.711 frame. Never interpret extension bytes as audio.
pub fn packet(data: &[u8], codec: Codec) -> Option<(u16, Frame)> {
    let (sequence, bytes) = payload(data, codec as u8)?;
    Some((sequence, decode_frame(bytes, codec)?))
}

pub fn payload(data: &[u8], pt: u8) -> Option<(u16, &[u8])> {
    if data.len() < 12 || data[0] >> 6 != 2 || data[1] & 127 != pt {
        return None;
    }
    let mut start = 12 + 4 * usize::from(data[0] & 15);
    if data[0] & 16 != 0 {
        let words = u16::from_be_bytes(data.get(start + 2..start + 4)?.try_into().ok()?);
        start += 4 + 4 * usize::from(words);
    }
    let mut end = data.len();
    if data[0] & 32 != 0 {
        let pad = usize::from(*data.last()?);
        if pad == 0 {
            return None;
        }
        end = end.checked_sub(pad)?;
    }
    Some((
        u16::from_be_bytes([data[2], data[3]]),
        data.get(start..end)?,
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    use Codec::*;

    #[test]
    fn g711_known_codewords_and_full_scale() {
        for (codec, code, pcm) in [
            (Pcmu, 0xff, 0),
            (Pcmu, 0x80, 32124),
            (Pcmu, 0, -32124),
            (Pcma, 0xd5, 8),
            (Pcma, 0x55, -8),
            (Pcma, 0xaa, 32256),
            (Pcma, 0x2a, -32256),
        ] {
            assert_eq!(codec.decode(code), pcm);
            assert_eq!(codec.encode(pcm), code);
        }
        assert_eq!(Pcmu.encode(i16::MIN), 0);
        assert_eq!(Pcma.encode(i16::MIN), 0x2a);
    }

    #[test]
    fn skips_csrc_extension_and_padding_but_rejects_truncated_packets() {
        let mut wire = vec![
            0xb1, 0x88, 0xab, 0xcd, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3, 0xbe, 0xde, 0, 1, 1, 2, 3,
            4,
        ];
        wire.extend([0xd5; SAMPLES]);
        wire.extend([0, 0, 0, 4]);
        assert_eq!(packet(&wire, Pcma), Some((0xabcd, [8; 160])));
        assert!(packet(&wire, Pcmu).is_none());
        for n in 0..wire.len() {
            assert!(packet(&wire[..n], Pcma).is_none());
        }
        *wire.last_mut().unwrap() = 0;
        assert!(packet(&wire, Pcma).is_none());
        wire[0] = 0x41;
        assert!(packet(&wire, Pcma).is_none());
    }
}

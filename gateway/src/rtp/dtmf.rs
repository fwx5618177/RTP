//! RFC 4733 single telephone events on the G.711 stream clock.
//! The prefix timer is local. No input digits go to call history or room events.
use crate::audio::payload;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

pub fn digit(input: &str) -> Option<u8> {
    let [key] = input.as_bytes() else { return None };
    b"0123456789*#ABCD"
        .iter()
        .position(|k| k == key)
        .map(|i| i as u8)
}

#[derive(Clone, Copy)]
pub struct Events {
    pub pt: u8,
    pub mask: u16,
}
impl Events {
    pub const OFFER: Self = Self {
        pt: 101,
        mask: u16::MAX,
    };
    pub fn supports(self, key: u8) -> bool {
        key < 16 && self.mask & (1 << key) != 0
    }
}

#[derive(Default)]
pub struct Keypad {
    prefix: Mutex<Option<Instant>>,
    muted: AtomicBool,
    // 0 = idle. Reserve only one digit, including its end repetitions.
    sending: AtomicU8,
}
impl Keypad {
    pub fn new(muted: bool) -> Arc<Self> {
        Arc::new(Self {
            muted: AtomicBool::new(muted),
            ..Self::default()
        })
    }
    pub fn muted(&self) -> bool {
        self.muted.load(Relaxed)
    }
    pub fn press(&self, key: u8) {
        let mut prefix = self.prefix.lock().unwrap();
        let now = Instant::now();
        if key == 6 && prefix.is_some_and(|at| now.duration_since(at) < Duration::from_secs(3)) {
            self.muted.fetch_xor(true, Relaxed);
        }
        *prefix = (key == 10).then_some(now);
    }
    pub fn queue(&self, key: u8) -> bool {
        key < 16
            && self
                .sending
                .compare_exchange(0, key + 1, Relaxed, Relaxed)
                .is_ok()
    }
    pub fn busy(&self) -> bool {
        self.sending.load(Relaxed) != 0
    }
}

#[derive(Default)]
pub(super) struct Receiver {
    last: Option<(u32, u32)>,
}
impl Receiver {
    pub fn accept(&mut self, wire: &[u8], events: Events, keys: &Keypad) -> Option<u16> {
        let (seq, body) = payload(wire, events.pt)?;
        let [key, flags, hi, lo] = *body else {
            return None;
        };
        if !events.supports(key) || flags & 0x40 != 0 || u16::from_be_bytes([hi, lo]) == 0 {
            return None;
        }
        let timestamp = u32::from_be_bytes(wire[4..8].try_into().ok()?);
        let ssrc = u32::from_be_bytes(wire[8..12].try_into().ok()?);
        if flags & 0x80 != 0
            && self
                .last
                .is_none_or(|(id, ts)| id != ssrc || timestamp.wrapping_sub(ts) as i32 > 0)
        {
            self.last = Some((ssrc, timestamp));
            keys.press(key);
        }
        Some(seq)
    }
}

#[derive(Default)]
pub(super) struct Sender {
    index: u8,
    start: u32,
}
impl Sender {
    // Five 20 ms updates, then the two redundant final reports. Sequence
    // numbers advance on every report, the event timestamp stays fixed.
    pub fn encode(&mut self, out: &mut [u8], events: Events, keys: &Keypad, ts: u32) {
        let key = keys.sending.load(Relaxed) - 1;
        if self.index == 0 {
            self.start = ts;
        }
        out[1] = events.pt | if self.index == 0 { 128 } else { 0 };
        out[4..8].copy_from_slice(&self.start.to_be_bytes());
        out[12] = key;
        out[13] = 10 | if self.index >= 4 { 128 } else { 0 };
        let duration = u16::from((self.index + 1).min(5)) * 160;
        out[14..16].copy_from_slice(&duration.to_be_bytes());
        self.index += 1;
        if self.index == 7 {
            self.index = 0;
            keys.sending.store(0, Relaxed);
        }
    }
}

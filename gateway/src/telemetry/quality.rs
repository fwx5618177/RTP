//! RTP network measurements are taken before the mixer or playout queue.
//! Sequence numbers, timestamps and the sender's clock are independent.
use super::setting;
use serde::Serialize;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub(super) struct Packets {
    pub received: u64,
    pub lost: u64,
    pub sent: u64,
}

#[derive(Default)]
pub(super) struct Receiver {
    highest: u16,
    seen: u128,
    previous: Option<(Instant, u32)>,
    pub(super) jitter_ms: f64,
}

impl Receiver {
    pub fn record(
        &mut self,
        totals: &mut Packets,
        seq: u16,
        timestamp: u32,
        hz: u32,
        arrival: Instant,
    ) {
        if let Some((prev_arrival, prev_timestamp)) = self.previous {
            // Keep a sliding bitmap so reordered packets repair gaps once,
            // including gaps spanning 65535 -> 0. Reject older duplicates.
            let delta = seq.wrapping_sub(self.highest) as i16;
            if delta > 0 {
                totals.lost += delta as u64 - 1;
                self.highest = seq;
                self.seen = self.seen.checked_shl(delta as u32).unwrap_or(0) | 1;
            } else {
                let Some(bit) = 1u128.checked_shl(u32::from(delta.unsigned_abs())) else {
                    return;
                };
                if self.seen & bit != 0 {
                    return;
                }
                self.seen |= bit;
                totals.lost -= 1;
            }
            // RFC 3550 interarrival jitter, converted to milliseconds. str0m
            // can deliver frames in sequence order with earlier receive times.
            let arrival_ms = if arrival >= prev_arrival {
                (arrival - prev_arrival).as_secs_f64() * 1000.0
            } else {
                -(prev_arrival - arrival).as_secs_f64() * 1000.0
            };
            let sent_ms =
                f64::from(timestamp.wrapping_sub(prev_timestamp) as i32) * 1000.0 / f64::from(hz);
            self.jitter_ms += ((arrival_ms - sent_ms).abs() - self.jitter_ms) / 16.0;
        } else {
            self.seen = u128::MAX;
            self.highest = seq;
        }
        totals.received += 1;
        self.previous = Some((arrival, timestamp));
    }

    pub fn sample(
        &self,
        totals: Packets,
        previous: Packets,
        rtt: Option<Duration>,
    ) -> Option<Quality> {
        let received = totals.received - previous.received;
        let lost = totals.lost.saturating_sub(previous.lost);
        if received == 0 {
            return None;
        }
        let packet_loss = 100.0 * lost as f64 / (lost + received) as f64;
        let rtt = rtt.map(|d| d.as_secs_f64() * 1000.0);
        Some(Quality {
            packet_loss,
            jitter: self.jitter_ms,
            rtt,
            mos: mos(packet_loss, self.jitter_ms, rtt),
        })
    }
}

// Simplified E-model. Clamp R before the polynomial so very high loss
// cannot turn a broken connection into a near-perfect MOS.
fn mos(loss: f64, jitter: f64, rtt: Option<f64>) -> f64 {
    let delay = rtt.unwrap_or_default() / 2.0;
    let impairment = 0.024 * delay + 0.11 * (delay - 177.3).max(0.0);
    let r = (93.2 - 2.5 * loss - 0.05 * jitter - impairment).clamp(0.0, 100.0);
    (1.0 + 0.035 * r + r * (r - 60.0) * (100.0 - r) * 7e-6).clamp(1.0, 4.5)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Quality {
    packet_loss: f64,
    jitter: f64,
    rtt: Option<f64>,
    mos: f64,
}

#[derive(Serialize)]
pub(super) struct Issue {
    #[serde(rename = "type")]
    pub metric: &'static str,
    value: f64,
    threshold: f64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Thresholds {
    packet_loss: f64,
    jitter: f64,
    rtt: f64,
    mos: f64,
}

impl Thresholds {
    pub fn load() -> std::io::Result<Self> {
        Ok(Self {
            packet_loss: setting("RTP_PACKET_LOSS_THRESHOLD", 5., 0.0..=100.0)?,
            jitter: setting("RTP_JITTER_THRESHOLD_MS", 50., 0.0..=60_000.0)?,
            rtt: setting("RTP_RTT_THRESHOLD_MS", 300., 0.0..=60_000.0)?,
            mos: setting("RTP_MOS_THRESHOLD", 3.5, 1.0..=4.5)?,
        })
    }

    pub fn issues(&self, q: &Quality) -> Vec<Issue> {
        let mut issues = Vec::new();
        for (metric, value, threshold) in [
            ("packet_loss", Some(q.packet_loss), self.packet_loss),
            ("jitter", Some(q.jitter), self.jitter),
            ("rtt", q.rtt, self.rtt),
            ("mos", Some(q.mos), self.mos),
        ] {
            if let Some(value) = value
                && if metric == "mos" {
                    value < threshold
                } else {
                    value > threshold
                }
            {
                issues.push(Issue {
                    metric,
                    value,
                    threshold,
                });
            }
        }
        issues
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repairs_loss_across_rollover_and_ignores_duplicates() {
        let mut rx = Receiver::default();
        let mut p = Packets::default();
        let t = Instant::now();
        for seq in [65534, 0, 0, 65535, 65535, 2] {
            rx.record(&mut p, seq, 0, 8000, t);
        }
        assert_eq!((p.received, p.lost), (4, 1));
        let q = rx.sample(p, Packets::default(), None).unwrap();
        assert_eq!(q.packet_loss, 20.);
        let prev = p;
        rx.record(&mut p, 1, 0, 8000, t);
        assert_eq!((p.received, p.lost), (5, 0));
        assert_eq!(rx.sample(p, prev, None).unwrap().packet_loss, 0.);
        assert!(rx.sample(p, p, None).is_none());
    }

    #[test]
    fn jitter_handles_timestamp_wrap_and_uses_the_negotiated_clock() {
        let t = Instant::now();
        for hz in [8000, 48000] {
            let mut rx = Receiver::default();
            let mut p = Packets::default();
            rx.record(&mut p, 99, u32::MAX - hz / 50 + 1, hz, t);
            rx.record(&mut p, 100, 0, hz, t + Duration::from_millis(20));
            assert!(rx.jitter_ms.abs() < 1e-6);
            rx.record(&mut p, 101, hz / 50, hz, t + Duration::from_millis(56));
            assert!((rx.jitter_ms - 1.).abs() < 1e-6);
        }
    }

    #[test]
    fn mos_is_monotonic_at_high_loss_and_issues_clear_on_recovery() {
        assert_eq!(mos(100., 0., None), 1.);
        assert!(mos(0., 0., None) > 4.3);
        assert!(mos(1., 0., Some(500.)) < mos(1., 0., None));
        let limits = Thresholds {
            packet_loss: 5.,
            jitter: 50.,
            rtt: 300.,
            mos: 3.5,
        };
        let bad = Quality {
            packet_loss: 6.,
            jitter: 51.,
            rtt: Some(301.),
            mos: 3.,
        };
        assert_eq!(limits.issues(&bad).len(), 4);
        let good = Quality {
            packet_loss: 5.,
            jitter: 50.,
            rtt: None,
            mos: 3.5,
        };
        assert!(limits.issues(&good).is_empty());
    }
}

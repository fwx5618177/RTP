//! Negotiate only 8 kHz telephone-event with a dynamic payload type.
use super::Message;
use crate::rtp::dtmf::{self, Events};

fn ranges(raw: &str) -> Option<u16> {
    let mut mask = 0;
    for token in raw.split(',') {
        let (lo, hi) = token.split_once('-').unwrap_or((token, token));
        let (lo, hi) = (lo.trim().parse::<u8>().ok()?, hi.trim().parse::<u8>().ok()?);
        if lo > hi {
            return None;
        }
        for key in lo..=hi.min(15) {
            mask |= 1u16 << key;
        }
    }
    (mask != 0).then_some(mask)
}
pub(super) fn negotiate(body: &str, formats: &[&str]) -> Option<Events> {
    let media = body.lines().skip_while(|l| !l.starts_with("m="));
    let mappings = media
        .clone()
        .filter_map(|v| v.strip_prefix("a=rtpmap:")?.split_once(' '));
    for (value, codec) in mappings.clone() {
        if !codec.trim().eq_ignore_ascii_case("telephone-event/8000") || !formats.contains(&value) {
            continue;
        }
        let pt = value.parse::<u8>().ok()?;
        if !(96..=127).contains(&pt) || mappings.clone().filter(|(p, _)| *p == value).count() != 1 {
            continue;
        }
        let mut params = media
            .clone()
            .filter_map(|v| v.strip_prefix("a=fmtp:")?.split_once(' '))
            .filter(|(p, _)| *p == value);
        let mask = match params.next() {
            Some((_, data)) => ranges(data)?,
            None => u16::MAX,
        };
        if params.next().is_none() {
            return Some(Events { pt, mask });
        }
    }
    None
}
pub(super) fn render(events: Option<Events>) -> (String, String) {
    let Some(e) = events else {
        return Default::default();
    };
    let mut values = Vec::new();
    let mut i = 0;
    while i < 16 {
        if !e.supports(i) {
            i += 1;
            continue;
        }
        let start = i;
        while e.supports(i + 1) {
            i += 1;
        }
        values.push(if i == start {
            i.to_string()
        } else {
            format!("{start}-{i}")
        });
        i += 1;
    }
    let pt = e.pt;
    (
        format!(" {pt}"),
        format!(
            "a=rtpmap:{pt} telephone-event/8000\r\na=fmtp:{pt} {}\r\n",
            values.join(",")
        ),
    )
}

pub(super) fn info(msg: &Message<'_>) -> Result<u8, &'static str> {
    const BAD: &str = "400 Invalid DTMF";
    if !msg
        .get("Content-Type")
        .is_some_and(|v| v.eq_ignore_ascii_case("application/dtmf-relay"))
    {
        return Err("415 Unsupported Media Type");
    }
    let mut signal = None;
    let mut duration = None;
    for line in msg.body.lines() {
        let (name, value) = line.split_once('=').ok_or(BAD)?;
        match name.trim().to_ascii_lowercase().as_str() {
            "signal" if signal.is_none() => signal = Some(dtmf::digit(value.trim()).ok_or(BAD)?),
            "duration" if duration.is_none() => {
                duration = Some(
                    value
                        .trim()
                        .parse::<u16>()
                        .ok()
                        .filter(|n| (40..=6000).contains(n))
                        .ok_or(BAD)?,
                )
            }
            _ => return Err(BAD),
        }
    }
    signal.ok_or(BAD)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn intersect_events_without_guessing_dynamic_types() {
        let data = "m=audio 123 RTP/AVP 8 106\r\na=rtpmap:106 telephone-event/8000\r\na=fmtp:106 0-9,11,14-17\r\n";
        let list = ["8", "106"];
        assert!(negotiate(data, &["8"]).is_none());
        assert!(negotiate(&data.replace("8000", "48000"), &list).is_none());
        assert!(negotiate(&data.replace("0-9", "9-0"), &list).is_none());
        assert!(negotiate(&(data.to_owned() + "a=rtpmap:106 other/8000\r\n"), &list).is_none());
        let e = negotiate(data, &list).unwrap();
        assert!(e.supports(11) && !e.supports(10));
        assert!(render(Some(e)).1.contains("0-9,11,14-15"));
    }
}

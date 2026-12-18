//! Room capacity and reservation policy. Database locking and media setup
//! stay in the transaction coordinator.
pub enum Entry {
    Reservation,
    Sip,
    RecoverSip {
        member: i64,
        call_id: String,
        checkpoint: serde_json::Value,
        next: serde_json::Value,
    },
    Browser {
        format: crate::media::Format,
        owner: Option<i64>,
        previous: Option<String>,
        next: String,
    },
}
impl Entry {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Reservation => "reserved",
            Self::Sip | Self::RecoverSip { .. } => "sip",
            Self::Browser { .. } => "webrtc",
        }
    }
}
#[derive(PartialEq, Debug)]
pub(super) enum Decision {
    Admit,
    Reuse(i64),
    Claim(i64),
    Conflict,
}

pub(super) fn decide(entry: &Entry, existing: Option<(i64, bool)>, full: bool) -> Decision {
    match (entry, existing) {
        (Entry::Reservation, Some((id, _))) => Decision::Reuse(id),
        (Entry::Browser { .. }, Some((id, true))) => Decision::Claim(id),
        (_, None) if !full => Decision::Admit,
        _ => Decision::Conflict,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_browser_can_claim_a_reserved_seat_even_at_capacity() {
        let browser = Entry::Browser {
            format: Default::default(),
            owner: Some(1),
            previous: None,
            next: String::new(),
        };
        assert_eq!(decide(&browser, Some((7, true)), true), Decision::Claim(7));
        assert_eq!(
            decide(&Entry::Sip, Some((7, true)), false),
            Decision::Conflict
        );
        assert_eq!(
            decide(&browser, Some((7, false)), false),
            Decision::Conflict
        );
        assert_eq!(
            decide(&Entry::Reservation, Some((7, false)), true),
            Decision::Reuse(7)
        );
        assert_eq!(decide(&browser, None, true), Decision::Conflict);
        assert_eq!(decide(&browser, None, false), Decision::Admit);
    }
}

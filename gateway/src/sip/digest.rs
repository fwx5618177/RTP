//! SIP UAS Digest for REGISTER and INVITE. Credentials are SHA-256 HA1
//! values, scoped to the fixed realm "rtp". The peer allowlist still applies.
use super::{Message, user};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    env, fs, io,
    net::SocketAddr,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

struct Challenge {
    peer: super::Peer,
    expires: Instant,
    request: [u8; 32],
    accepted: Option<([u8; 32], String)>,
}

pub struct Authenticator {
    accounts: HashMap<String, String>,
    challenges: HashMap<String, Challenge>,
}

pub(super) struct Proof {
    nonce: String,
    fingerprint: [u8; 32],
}

impl Authenticator {
    pub(super) fn enabled(&self) -> bool {
        !self.accounts.is_empty()
    }

    pub fn load() -> io::Result<Self> {
        let mut accounts: HashMap<String, String> = HashMap::new();
        if let Some(path) = env::var_os("SIP_DIGEST_FILE") {
            accounts = serde_json::from_slice(&fs::read(path)?)
                .map_err(|_| io::Error::other("invalid SIP_DIGEST_FILE JSON"))?;
            if accounts.is_empty()
                || accounts.iter().any(|(ext, ha1)| {
                    !(1..=10).contains(&ext.len())
                        || !ext.bytes().all(|b| b.is_ascii_digit())
                        || ha1.len() != 64
                        || !ha1.bytes().all(|b| b.is_ascii_hexdigit())
                })
            {
                return Err(io::Error::other(
                    "expected numeric extensions and SHA-256 HA1 values in SIP_DIGEST_FILE",
                ));
            }
            for value in accounts.values_mut() {
                value.make_ascii_lowercase()
            }
        }
        Ok(Self {
            accounts,
            challenges: HashMap::new(),
        })
    }

    pub(super) fn check(
        &mut self,
        msg: &Message<'_>,
        peer: super::Peer,
        local: SocketAddr,
    ) -> Result<Option<Proof>, String> {
        let mut line = msg.first.split_ascii_whitespace();
        let method = line.next().unwrap_or_default();
        if self.accounts.is_empty() || !matches!(method, "REGISTER" | "INVITE" | "INFO") {
            return Ok(None);
        }
        let uri = line.next().unwrap_or_default();
        let identity = if method == "REGISTER" { "To" } else { "From" };
        let Some(ext) = msg.get(identity).and_then(user) else {
            return Err(msg.respond("403 Forbidden", local, ""));
        };
        let id = msg.get("Call-ID").unwrap();
        let request = Sha256::digest(format!("{method}\n{uri}\n{ext}\n{id}")).into();
        let now = Instant::now();
        self.challenges.retain(|_, entry| entry.expires > now);
        let challenge = |auth: &mut Self| {
            if auth.challenges.len() >= 1024 {
                return msg.respond("503 Service Unavailable", local, "");
            }
            let nonce = format!("{:032x}", rand::random::<u128>());
            auth.challenges.insert(
                nonce.clone(),
                Challenge {
                    peer,
                    request,
                    expires: now + Duration::from_secs(60),
                    accepted: None,
                },
            );
            let header = format!(
                "WWW-Authenticate: Digest realm=\"rtp\", nonce=\"{nonce}\", algorithm=SHA-256, qop=\"auth\"\r\n"
            );
            msg.respond_with("401 Unauthorized", local, "", &header)
        };
        let Some(raw) = msg.get("Authorization") else {
            return Err(challenge(self));
        };
        let forbidden = || msg.respond("403 Forbidden", local, "");
        let fields = parse(raw).ok_or_else(forbidden)?;
        let nonce = *fields.get("nonce").ok_or_else(forbidden)?;
        let Some(entry) = self.challenges.get(nonce) else {
            return Err(challenge(self));
        };
        if entry.peer != peer || entry.request != request {
            return Err(forbidden());
        }
        let fingerprint = Sha256::digest(format!(
            "{}\r\n{}\r\n\r\n{}",
            msg.first, msg.headers, msg.body
        ))
        .into();
        if let Some((previous, response)) = &entry.accepted {
            // A UDP retransmission gets the cached reply without renewing a
            // registration or repeating an INVITE. Reject every modified reuse.
            return Err(if *previous == fingerprint {
                response.clone()
            } else {
                forbidden()
            });
        }
        for (key, value) in [
            ("username", ext),
            ("realm", "rtp"),
            ("uri", uri),
            ("nc", "00000001"),
            ("qop", "auth"),
        ] {
            if fields.get(key) != Some(&value) {
                return Err(forbidden());
            }
        }
        if !fields
            .get("algorithm")
            .is_some_and(|s| s.eq_ignore_ascii_case("SHA-256"))
        {
            return Err(forbidden());
        }
        let cnonce = fields
            .get("cnonce")
            .filter(|s| !s.is_empty())
            .ok_or_else(forbidden)?;
        let supplied = fields.get("response").ok_or_else(forbidden)?;
        let ha1 = self.accounts.get(ext).ok_or_else(forbidden)?;
        let ha2 = hex::encode(Sha256::digest(format!("{method}:{uri}")));
        let expected = hex::encode(Sha256::digest(format!(
            "{ha1}:{nonce}:00000001:{cnonce}:auth:{ha2}"
        )));
        if !bool::from(expected.as_bytes().ct_eq(supplied.as_bytes())) {
            return Err(forbidden());
        }
        Ok(Some(Proof {
            nonce: nonce.to_owned(),
            fingerprint,
        }))
    }
    pub(super) fn remember(&mut self, proof: Option<Proof>, response: &str) {
        if let Some(proof) = proof
            && let Some(entry) = self.challenges.get_mut(&proof.nonce)
        {
            entry.accepted = Some((proof.fingerprint, response.to_owned()));
        }
    }
}

fn parse(value: &str) -> Option<HashMap<String, &str>> {
    let (scheme, mut rest) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("Digest") {
        return None;
    }
    let mut fields = HashMap::new();
    loop {
        let (key, value) = rest.trim_start().split_once('=')?;
        let value = value.trim_start();
        let (field, tail) = if let Some(quoted) = value.strip_prefix('"') {
            let (field, tail) = quoted.split_once('"')?;
            if field.contains('\\') {
                return None;
            }
            (field, tail.trim_start())
        } else {
            let end = value.find(',').unwrap_or(value.len());
            (value[..end].trim(), &value[end..])
        };
        if key.is_empty()
            || field.chars().any(char::is_control)
            || fields
                .insert(key.trim().to_ascii_lowercase(), field)
                .is_some()
        {
            return None;
        }
        if tail.is_empty() {
            return Some(fields);
        }
        rest = tail.strip_prefix(',')?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_quoted_commas_and_rejects_ambiguous_credentials() {
        assert_eq!(
            parse(r#"Digest cnonce="a,b", nc=00000001"#).unwrap()["cnonce"],
            "a,b"
        );
        assert!(parse("Digest nonce=x, NONCE=y").is_none());
        assert!(parse("Digest nc=1, cnonce=\"abc").is_none());
    }
}

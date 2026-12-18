//! SIP wire syntax and dialog request construction.
use std::net::SocketAddr;

// UDP can infer an omitted length from the datagram. TLS needs an explicit
// length. Both reject duplicates, including the compact "l" spelling.
pub(super) fn content_length(headers: &str) -> Result<Option<usize>, ()> {
    let mut length = None;
    for line in headers.split("\r\n") {
        let (name, value) = line.split_once(':').ok_or(())?;
        if name.trim().eq_ignore_ascii_case("content-length")
            || name.trim().eq_ignore_ascii_case("l")
        {
            let digits = value.trim();
            if length.is_some() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(());
            }
            length = Some(digits.parse().map_err(|_| ())?);
        }
    }
    Ok(length)
}

pub(super) struct Message<'a> {
    pub(super) secure: bool,
    pub(super) first: &'a str,
    pub(super) headers: &'a str,
    pub(super) body: &'a str,
}
impl<'a> Message<'a> {
    pub(super) fn parse(raw: &'a str, secure: bool) -> Option<Self> {
        let (headers, body) = raw.split_once("\r\n\r\n")?;
        let (first, headers) = headers.split_once("\r\n")?;
        if std::iter::once(first)
            .chain(headers.split("\r\n"))
            .any(|line| line.chars().any(|c| c.is_control() && c != '\t'))
        {
            return None;
        }
        let msg = Self {
            secure,
            first,
            headers,
            body,
        };
        if content_length(headers)
            .ok()?
            .is_some_and(|length| length != body.len())
        {
            return None;
        }
        for name in ["Via", "To", "From", "Call-ID", "CSeq"] {
            let mut values = headers
                .lines()
                .filter_map(|h| h.split_once(':'))
                .filter(|(key, _)| key.eq_ignore_ascii_case(name));
            if values.next()?.1.trim().is_empty() || (name != "Via" && values.next().is_some()) {
                return None;
            }
        }
        let transport = if secure { "SIP/2.0/TLS" } else { "SIP/2.0/UDP" };
        if !msg
            .get("Via")?
            .split_ascii_whitespace()
            .next()?
            .eq_ignore_ascii_case(transport)
        {
            return None;
        }
        let mut line = first.split_ascii_whitespace();
        let method = line.next()?;
        if method != "SIP/2.0" {
            let uri = line.next()?;
            if (!secure
                && uri
                    .get(..5)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("sips:")))
                || line.next()? != "SIP/2.0"
                || line.next().is_some()
                || msg.sequence(method).is_none()
            {
                return None;
            }
        }
        Some(msg)
    }
    // Match only the top Via. Parameters such as received and rport
    // may be added by the peer, but a branch is unique to one transaction.
    pub(super) fn matches_branch(&self, branch: u64) -> bool {
        let Some(top) = self.get("Via").and_then(|v| v.split(',').next()) else {
            return false;
        };
        let mut branches = top.split(';').skip(1).filter_map(|part| {
            let (key, value) = part.split_once('=')?;
            key.trim()
                .eq_ignore_ascii_case("branch")
                .then(|| value.trim())
        });
        branches
            .next()
            .is_some_and(|value| value == format!("z9hG4bK{branch:016x}"))
            && branches.next().is_none()
    }

    pub(super) fn sequence(&self, method: &str) -> Option<u32> {
        let mut fields = self.get("CSeq")?.split_ascii_whitespace();
        let seq = fields.next()?.parse::<u32>().ok()?;
        (fields.next()? == method && fields.next().is_none()).then_some(seq)
    }
    pub(super) fn get(&self, key: &str) -> Option<&'a str> {
        self.headers
            .lines()
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.trim())
    }
    pub(super) fn respond(&self, status: &str, local: SocketAddr, body: &str) -> String {
        self.respond_with(status, local, body, "")
    }
    pub(super) fn respond_with(
        &self,
        status: &str,
        local: SocketAddr,
        body: &str,
        extra: &str,
    ) -> String {
        let mut to = self.get("To").unwrap().to_owned();
        if !super::recovery::in_dialog(&to) {
            to.push_str(&format!(";tag={:016x}", rand::random::<u64>()));
        }
        self.render(status, local, body, extra, &to)
    }
    pub(super) fn answer_in_dialog(
        &self,
        local: SocketAddr,
        body: &str,
        dialog: &Dialog,
    ) -> String {
        // Preserve the original local tag even for peers omitting it on re-INVITE.
        self.render("200 OK", local, body, "", &dialog.from)
    }
    fn render(&self, status: &str, local: SocketAddr, body: &str, extra: &str, to: &str) -> String {
        let contact = if self.first.starts_with("REGISTER ") {
            self.get("Contact").unwrap_or("").to_owned()
        } else {
            format!(
                "<{}:bridge@{local}>",
                if self.secure { "sips" } else { "sip" }
            )
        };
        format!(
            "SIP/2.0 {status}\r\nVia: {}\r\nFrom: {}\r\nTo: {to}\r\nCall-ID: {}\r\nCSeq: {}\r\nContact: {contact}\r\n{extra}{}",
            self.get("Via").unwrap(),
            self.get("From").unwrap(),
            self.get("Call-ID").unwrap(),
            self.get("CSeq").unwrap(),
            content(body)
        )
    }
}

fn content(body: &str) -> String {
    let ty = if body.is_empty() {
        ""
    } else {
        "Content-Type: application/sdp\r\n"
    };
    format!("{ty}Content-Length: {}\r\n\r\n{body}", body.len())
}
pub(super) fn user(uri: &str) -> Option<&str> {
    let digits = uri
        .split_once("sips:")
        .or_else(|| uri.split_once("sip:"))?
        .1
        .split_once('@')?
        .0;
    ((1..=10).contains(&digits.len()) && digits.bytes().all(|c| c.is_ascii_digit()))
        .then_some(digits)
}

pub(super) struct Dialog {
    pub(super) local_seq: u32,
    pub(super) secure: bool,
    pub(super) branch: u64,
    pub(super) uri: String,
    pub(super) from: String,
    pub(super) to: String,
}
impl Dialog {
    pub(super) fn request(&self, local: SocketAddr, id: &str, method: &str, body: &str) -> String {
        let branch = if matches!(method, "INVITE" | "CANCEL") {
            self.branch
        } else {
            rand::random()
        };
        self.render_request(local, id, method, body, branch)
    }
    // A non-2xx ACK is part of the rejected INVITE transaction.
    pub(super) fn rejected_ack(&self, local: SocketAddr, id: &str) -> String {
        self.render_request(local, id, "ACK", "", self.branch)
    }
    fn render_request(
        &self,
        local: SocketAddr,
        id: &str,
        method: &str,
        body: &str,
        branch: u64,
    ) -> String {
        let transport = if self.secure { "TLS" } else { "UDP" };
        let scheme = if self.secure { "sips" } else { "sip" };
        let seq = self.local_seq + u32::from(method == "BYE");
        format!(
            "{method} {} SIP/2.0\r\nVia: SIP/2.0/{transport} {local};branch=z9hG4bK{:016x}\r\nMax-Forwards: 70\r\nFrom: {}\r\nTo: {}\r\nCall-ID: {id}\r\nCSeq: {seq} {method}\r\nContact: <{scheme}:bridge@{local}>\r\n{}",
            self.uri,
            branch,
            self.from,
            self.to,
            content(body)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_original_transaction_branch_can_complete_an_invite() {
        let branch = "z9hG4bK000000000000000a";
        for (params, accept) in [
            (
                format!("rport=5070;Branch={branch};received=127.0.0.1"),
                true,
            ),
            (format!("branch={branch};branch=other"), false),
            (
                format!("branch=other, SIP/2.0/TLS peer;branch={branch}"),
                false,
            ),
            (format!("branch={branch}extra"), false),
            (String::from("rport"), false),
        ] {
            let raw = format!(
                "SIP/2.0 491 Request Pending\r\nVia: SIP/2.0/TLS peer;{params}\r\nFrom: a\r\nTo: b\r\nCall-ID: c\r\nCSeq: 2 INVITE\r\nContent-Length: 0\r\n\r\n"
            );
            let msg = Message::parse(&raw, true).unwrap();
            assert_eq!(msg.matches_branch(10), accept);
        }
    }

    #[test]
    fn validate_transport_and_transaction_before_dispatch() {
        let request = "OPTIONS sip:1@localhost SIP/2.0\r\nVia: SIP/2.0/UDP localhost\r\nFrom: x\r\nTo: y\r\nCall-ID: a\r\nCSeq: 1 OPTIONS\r\nContent-Length: 0\r\n\r\n";
        assert!(Message::parse(request, false).is_some());
        assert!(Message::parse(request, true).is_none());
        for invalid in [
            request.replace("sip:", "sips:"),
            request.replace("1 OPTIONS", "1 BYE"),
            request.replace("To: y", "To: y\r\ntO: other"),
            request.replace("CSeq: 1", "CSeq: 2 OPTIONS\r\nCSeq: 1"),
            request.replace("Content-Length:", "l: 0\r\nContent-Length:"),
        ] {
            assert!(Message::parse(&invalid, false).is_none())
        }
    }
}

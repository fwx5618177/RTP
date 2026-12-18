use std::io::{BufRead, BufReader};
use std::{
    io::{Read, Write},
    net::{TcpStream, UdpSocket},
    process::{Child, Command, Stdio},
    time::Duration,
};

#[path = "calls/secure.rs"]
mod secure;

struct Bridge {
    child: Child,
    http: String,
    sip: String,
}
impl Drop for Bridge {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }
        #[cfg(unix)]
        let _ = Command::new("kill")
            .args(["-INT", &self.child.id().to_string()])
            .status();
        #[cfg(not(unix))]
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Bridge {
    fn start() -> Self {
        Self::with_digest(None)
    }

    fn with_digest(path: Option<&std::path::Path>) -> Self {
        Self::configured(path, None)
    }

    fn configured(path: Option<&std::path::Path>, tls: Option<&std::path::Path>) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rtp-bridge"));
        for name in [
            "SIP_TRANSPORT",
            "SIP_TLS_CERT",
            "SIP_TLS_KEY",
            "SIP_TLS_CLIENT_CA",
        ] {
            command.env_remove(name);
        }
        if let Some(dir) = tls {
            command
                .env("SIP_TRANSPORT", "tls")
                .env("SIP_AUTO_RESUME", "1")
                .env("SIP_TLS_CERT", dir.join("certificate.pem"))
                .env("SIP_TLS_KEY", dir.join("key.pem"))
                .env("SIP_TLS_CLIENT_CA", dir.join("certificate.pem"));
        }
        command.env_remove("SIP_DIGEST_FILE");
        if let Some(path) = path {
            command.env("SIP_DIGEST_FILE", path);
        }
        let mut child = command
            .env_remove("SIP_BIND_IP")
            .env_remove("SIP_PEERS")
            .env(
                "DATABASE_URL",
                std::env::var("RTP_TEST_DATABASE_URL")
                    .expect("set RTP_TEST_DATABASE_URL to a migrated, disposable database"),
            )
            .env("HTTP_BIND_IP", "127.0.0.1")
            .env_remove("PUBLIC_ORIGIN")
            .env_remove("RTP_ALERT_WEBHOOK")
            .env_remove("RTP_ALERT_EMAIL")
            .env_remove("RTP_ALERT_SYSLOG")
            .env("RTP_TOKEN", "sip-test-admin")
            .env("HTTP_PORT", "0")
            .env("SIP_PORT", "0")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let mut words = line.split_whitespace();
        let mut server = Self {
            child,
            http: String::new(),
            sip: String::new(),
        };
        assert_eq!(words.next(), Some("listening"), "server failed to start");
        server.http = words.next().unwrap().into();
        server.sip = words.next().unwrap().into();
        server
    }

    fn request(&self, method: &str, path: &str, body: &str) -> String {
        let mut s = TcpStream::connect(&self.http).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        write!(s,"{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer sip-test-admin\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",self.http,body.len()).unwrap();
        let mut answer = String::new();
        s.read_to_string(&mut answer).unwrap();
        answer
    }
}

fn socket() -> UdpSocket {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    s
}
fn recv(s: &UdpSocket) -> String {
    let mut buf = [0; 4096];
    let n = s.recv(&mut buf).unwrap();
    String::from_utf8(buf[..n].to_vec()).unwrap()
}
fn header<'a>(msg: &'a str, name: &str) -> &'a str {
    msg.lines()
        .find_map(|l| l.strip_prefix(name))
        .unwrap()
        .trim()
}
fn request(method: &str, ext: &str, id: &str, body: &str) -> String {
    format!(
        "{method} sip:{ext}@127.0.0.1 SIP/2.0\r\nVia: SIP/2.0/UDP 127.0.0.1:5099;branch=z9hG4bK{id}\r\nFrom: <sip:6001@localhost>;tag=abc\r\nTo: <sip:{ext}@localhost>\r\nCall-ID: {id}\r\nCSeq: 1 {method}\r\nContact: <sip:6001@127.0.0.1:5099>\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}
fn offer(s: &UdpSocket, pt: u8) -> String {
    format!(
        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=test\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio {} RTP/AVP {pt}\r\na=ptime:20\r\n",
        s.local_addr().unwrap().port()
    )
}
fn join(b: &Bridge, room: &str, id: &str, pt: u8) -> (UdpSocket, UdpSocket) {
    let signal = socket();
    signal.connect(&b.sip).unwrap();
    let media = socket();
    let invite = request("INVITE", room, id, &offer(&media, pt));
    signal.send(invite.as_bytes()).unwrap();
    let answer = recv(&signal);
    assert!(answer.starts_with("SIP/2.0 200"), "{answer}");
    signal.send(invite.as_bytes()).unwrap();
    assert_eq!(recv(&signal), answer, "retransmit changed the dialog");
    let port = header(&answer, "m=audio ")
        .split_whitespace()
        .next()
        .unwrap();
    media.connect(format!("127.0.0.1:{port}")).unwrap();
    signal
        .send(request("ACK", room, id, "").as_bytes())
        .unwrap();
    (signal, media)
}
fn send_audio(media: &UdpSocket, pt: u8, code: u8, seq: u8) {
    let mut p = vec![0x80, pt, 0, seq, 0, 0, 0, 0, 0, 0, 0, 1];
    p.extend([code; 160]);
    media.send(&p).unwrap();
}

#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn phones_exchange_audio_across_codecs_without_self_or_adjacent_room_leakage() {
    let b = Bridge::start();
    let (a, ma) = join(&b, "9123", "alice", 0);
    let remote = Bridge::start();
    let (_b, mb) = join(&remote, "9123", "bob", 8);
    let (_c, mc) = join(&b, "9124", "carol", 0);
    let mut buf = [0; 512];
    let mut heard = [false; 2];
    for seq in 0..15 {
        send_audio(&ma, 0, 0x80, seq);
        send_audio(&mb, 8, 0x2a, seq);
        send_audio(&mc, 0, 0x80, seq);
        for (i, m) in [&ma, &mb, &mc].iter().enumerate() {
            assert_eq!(m.recv(&mut buf).unwrap(), 172);
            assert_eq!(buf[1] & 127, [0, 8, 0][i]);
            match i {
                0 => heard[0] |= buf[12..172] == [0; 160],
                1 => heard[1] |= buf[12..172] == [0xaa; 160],
                _ => assert_eq!(buf[12..172], [0xff; 160]),
            }
        }
    }
    assert_eq!(heard, [true, true]);
    a.send(request("BYE", "9123", "alice", "").as_bytes())
        .unwrap();
    assert!(recv(&a).starts_with("SIP/2.0 200"));
    let info = b.request("GET", "/api/rooms/123", "");
    assert!(info.contains("\"participants\":1"), "{info}");
}
#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn refuses_unsupported_codec_without_opening_room() {
    let b = Bridge::start();
    let s = socket();
    s.connect(&b.sip).unwrap();
    s.send(request("INVITE", "9123", "bad", &offer(&socket(), 111)).as_bytes())
        .unwrap();
    assert!(recv(&s).starts_with("SIP/2.0 488"));
    assert!(
        b.request("GET", "/api/rooms/123", "")
            .starts_with("HTTP/1.1 404")
    );
}

#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn registered_extension_can_be_invited_from_http_and_hung_up() {
    let b = Bridge::start();
    let s = socket();
    let phone_gateway = Bridge::start();
    s.connect(&phone_gateway.sip).unwrap();
    let body = r#"{"extension":"6001","roomId":"123"}"#;
    assert!(
        b.request("POST", "/api/pbx/call", body)
            .starts_with("HTTP/1.1 404")
    );
    s.send(request("REGISTER", "6001", "registration", "").as_bytes())
        .unwrap();
    assert!(recv(&s).starts_with("SIP/2.0 200"));
    let accepted = b.request("POST", "/api/pbx/call", body);
    assert!(accepted.starts_with("HTTP/1.1 202"), "{accepted}");
    let invite = recv(&s);
    assert!(invite.starts_with("INVITE sip:6001@"));
    let id = header(&invite, "Call-ID:");
    assert!(accepted.contains(id));
    let path = format!("/api/pbx/call/{id}");
    assert!(
        b.request("GET", &path, "")
            .contains("\"state\":\"inviting\"")
    );
    let media = socket();
    let sdp = offer(&media, 0);
    let reply = format!(
        "SIP/2.0 200 OK\r\nVia: {}\r\nFrom: {}\r\nTo: {};tag=desk\r\nCall-ID: {id}\r\nCSeq: 1 INVITE\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
        header(&invite, "Via:"),
        header(&invite, "From:"),
        header(&invite, "To:"),
        sdp.len()
    );
    s.send(reply.as_bytes()).unwrap();
    assert!(recv(&s).starts_with("ACK "));
    let mut buf = [0; 512];
    assert_eq!(media.recv(&mut buf).unwrap(), 172);
    assert!(
        b.request("GET", &path, "")
            .contains("\"state\":\"answered\"")
    );
    let hangup = b.request("DELETE", &format!("/api/pbx/call/{id}"), "");
    assert!(hangup.starts_with("HTTP/1.1 204"), "{hangup}");
    assert!(recv(&s).starts_with("BYE "));
    assert!(b.request("GET", &path, "").starts_with("HTTP/1.1 404"));
    assert!(
        b.request("GET", "/api/rooms/123", "")
            .starts_with("HTTP/1.1 404")
    );
}

#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn cancellation_uses_invite_branch_and_ends_registration_on_expiry() {
    let b = Bridge::start();
    let phone = socket();
    phone.connect(&b.sip).unwrap();
    phone
        .send(request("REGISTER", "6001", "registration", "").as_bytes())
        .unwrap();
    assert!(recv(&phone).starts_with("SIP/2.0 200"));
    let body = r#"{"extension":"6001","roomId":"123"}"#;
    assert!(
        b.request("POST", "/api/pbx/call", body)
            .starts_with("HTTP/1.1 202")
    );
    let invite = recv(&phone);
    let id = header(&invite, "Call-ID:");
    assert!(b.request("GET", "/api/pbx/channels", "").contains(id));
    assert!(
        b.request("GET", "/api/pbx/call/status/6001", "")
            .contains(id)
    );
    assert!(
        b.request("DELETE", &format!("/api/pbx/call/{id}"), "")
            .starts_with("HTTP/1.1 204")
    );
    let cancel = recv(&phone);
    assert!(cancel.starts_with("CANCEL "));
    assert_eq!(header(&cancel, "Via:"), header(&invite, "Via:"));
    assert_eq!(header(&cancel, "Call-ID:"), id);
    let unregister = request("REGISTER", "6001", "registration", "")
        .replace("Content-Length:", "Expires: 0\r\nContent-Length:");
    phone.send(unregister.as_bytes()).unwrap();
    assert!(recv(&phone).starts_with("SIP/2.0 200"));
    assert!(
        b.request("POST", "/api/pbx/call", body)
            .starts_with("HTTP/1.1 404")
    );
}

#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn jitter_window_reorders_frames_across_rollover_and_discards_duplicates() {
    let b = Bridge::start();
    let (_a, ma) = join(&b, "9123", "first", 0);
    let (_b, mb) = join(&b, "9123", "second", 0);
    for (n, code) in [
        (65534u16, 0x90),
        (0, 0x92),
        (65535, 0x91),
        (65535, 0x91),
        (1, 0x93),
    ] {
        let mut p = vec![0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        p[2..4].copy_from_slice(&n.to_be_bytes());
        p.extend([code; 160]);
        ma.send(&p).unwrap();
    }
    let mut audio = Vec::new();
    for _ in 0..12 {
        let mut buf = [0; 512];
        mb.recv(&mut buf).unwrap();
        if buf[12] != 0xff {
            audio.push(buf[12]);
        }
    }
    assert_eq!(audio, [0x90, 0x91, 0x92, 0x93]);
}

#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn reinvite_moves_media_and_preserves_room_membership() {
    let b = Bridge::start();
    let (phone, _old) = join(&b, "9123", "routed", 0);
    let media = socket();
    let new =
        request("INVITE", "9123", "routed", &offer(&media, 8)).replace("1 INVITE", "2 INVITE");
    phone.send(new.as_bytes()).unwrap();
    let answer = recv(&phone);
    assert!(
        answer.contains("CSeq: 2 INVITE") && answer.contains("RTP/AVP 8"),
        "{answer}"
    );
    phone
        .send(
            request("ACK", "9123", "routed", "")
                .replace("1 ACK", "2 ACK")
                .as_bytes(),
        )
        .unwrap();
    let mut buf = [0; 200];
    assert_eq!(media.recv(&mut buf).unwrap(), 172);
    assert_eq!(buf[1], 8);
    assert!(
        b.request("GET", "/api/rooms/123", "")
            .contains("\"participants\":1")
    );
}

#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn a_configured_peer_list_excludes_other_sources() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rtp-bridge"))
        .env("RTP_TOKEN", "sip-test-admin")
        .env("HTTP_PORT", "0")
        .env("SIP_PORT", "0")
        .env(
            "DATABASE_URL",
            std::env::var("RTP_TEST_DATABASE_URL")
                .expect("set RTP_TEST_DATABASE_URL to a migrated, disposable database"),
        )
        .env("HTTP_BIND_IP", "127.0.0.1")
        .env_remove("PUBLIC_ORIGIN")
        .env_remove("RTP_ALERT_WEBHOOK")
        .env_remove("RTP_ALERT_EMAIL")
        .env_remove("RTP_ALERT_SYSLOG")
        .env("SIP_BIND_IP", "127.0.0.1")
        .env("SIP_PEERS", "127.0.0.2")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let server = Bridge {
        child,
        http: String::new(),
        sip: line.split_whitespace().nth(2).unwrap().into(),
    };
    let s = socket();
    s.connect(&server.sip).unwrap();
    s.send(request("REGISTER", "6001", "reg", "").as_bytes())
        .unwrap();
    s.set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    assert!(s.recv(&mut [0; 1024]).is_err());
}

#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn operator_hangs_up_an_inbound_call_with_matching_dialog_tags() {
    let b = Bridge::start();
    let (phone, media) = join(&b, "9123", "inbound", 0);
    media.recv(&mut [0; 512]).unwrap();
    let response = b.request("DELETE", "/api/pbx/call/inbound", "");
    assert!(response.starts_with("HTTP/1.1 204"), "{response}");
    let bye = recv(&phone);
    assert!(bye.starts_with("BYE sip:6001@"));
    assert!(header(&bye, "From:").starts_with("<sip:9123@localhost>;tag="));
    assert_eq!(header(&bye, "To:"), "<sip:6001@localhost>;tag=abc");
    assert_eq!(header(&bye, "Call-ID:"), "inbound");
    assert!(
        b.request("GET", "/api/rooms/123", "")
            .starts_with("HTTP/1.1 404")
    );
}

#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn crashed_node_loses_its_seat_and_dialog_without_evicting_other_nodes() {
    let survivor = Bridge::start();
    let mut failed = Bridge::start();
    let (_a, _ma) = join(&survivor, "9432", "survivor", 0);
    let (_b, _mb) = join(&failed, "9432", "lost", 0);
    assert!(
        survivor
            .request("GET", "/api/rooms/432", "")
            .contains("\"participants\":2")
    );
    assert!(
        survivor
            .request("GET", "/api/pbx/call/lost", "")
            .starts_with("HTTP/1.1 200")
    );
    failed.child.kill().unwrap();
    failed.child.wait().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(14);
    loop {
        let room = survivor.request("GET", "/api/rooms/432", "");
        let call = survivor.request("GET", "/api/pbx/call/lost", "");
        if room.contains("\"participants\":1") && call.starts_with("HTTP/1.1 404") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "stale lease: {room} {call}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(
        survivor
            .request("GET", "/api/pbx/call/survivor", "")
            .starts_with("HTTP/1.1 200")
    );
    let (_phone, _media) = join(&survivor, "9432", "lost", 0);
    assert!(
        survivor
            .request("GET", "/api/rooms/432", "")
            .contains("\"participants\":2")
    );
}

#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn sip_digest_verifies_registration_and_invite_before_creating_state() {
    use sha2::{Digest, Sha256};
    let hash = |text: &str| hex::encode(Sha256::digest(text));
    let ha1 = hash("6001:rtp:local-test-password");
    let path = std::env::temp_dir().join(format!("rtp-test-{:032x}.json", rand::random::<u128>()));
    std::fs::write(&path, serde_json::json!({"6001":ha1}).to_string()).unwrap();
    let b = Bridge::with_digest(Some(&path));
    std::fs::remove_file(path).unwrap();
    let phone = socket();
    let media = socket();
    phone.connect(&b.sip).unwrap();
    let exchange = |text: &str| {
        phone.send(text.as_bytes()).unwrap();
        recv(&phone)
    };
    for (method, ext, id, body) in [
        ("REGISTER", "6001", "digest-registration", String::new()),
        ("INVITE", "9517", "digest-invite", offer(&media, 0)),
    ] {
        let unsigned = request(method, ext, id, &body);
        let reply = exchange(&unsigned);
        assert!(reply.starts_with("SIP/2.0 401"), "{reply}");
        let challenge = header(&reply, "WWW-Authenticate:");
        assert!(challenge.contains("algorithm=SHA-256"));
        let nonce = challenge
            .split("nonce=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        let uri = format!("sip:{ext}@127.0.0.1");
        let ha2 = hash(&format!("{method}:{uri}"));
        let response = hash(&format!("{ha1}:{nonce}:00000001:1234abcd:auth:{ha2}"));
        let auth = format!(
            "Authorization: Digest username=\"6001\", realm=\"rtp\", nonce=\"{nonce}\", uri=\"{uri}\", algorithm=SHA-256, response=\"{response}\", qop=auth, cnonce=\"1234abcd\", nc=00000001\r\n"
        );
        let signed = unsigned.replace("CSeq: 1 ", &format!("{auth}CSeq: 2 "));
        assert!(exchange(&signed.replace(&response, &"0".repeat(64))).starts_with("SIP/2.0 403"));
        assert!(
            b.request("GET", "/api/rooms/517", "")
                .starts_with("HTTP/1.1 404")
        );
        let ok = exchange(&signed);
        assert!(ok.starts_with("SIP/2.0 200"), "{ok}");
        assert_eq!(exchange(&signed), ok);
        assert!(exchange(&signed.replace("CSeq: 2 ", "CSeq: 3 ")).starts_with("SIP/2.0 403"));
    }
    assert!(
        b.request("GET", "/api/rooms/517", "")
            .contains("\"participants\":1")
    );
}

#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn hold_resume_restricts_each_direction_and_does_not_duplicate_a_seat() {
    let b = Bridge::start();
    let (signal, _initial) = join(&b, "9751", "hold", 0);
    let (_other, listener) = join(&b, "9751", "talker", 0);
    let mut buf = [0; 512];
    for (i, (remote, local, send, receive)) in [
        ("inactive", "inactive", false, false),
        ("recvonly", "sendonly", true, false),
        ("sendonly", "recvonly", false, true),
        ("sendrecv", "sendrecv", true, true),
    ]
    .into_iter()
    .enumerate()
    {
        let media = socket();
        let seq = i + 2;
        let sdp = format!("{}a={remote}\r\n", offer(&media, 0));
        let req =
            request("INVITE", "9751", "hold", &sdp).replace("1 INVITE", &format!("{seq} INVITE"));
        signal.send(req.as_bytes()).unwrap();
        let answer = recv(&signal);
        assert!(
            answer.starts_with("SIP/2.0 200") && answer.contains(&format!("a={local}\r\n")),
            "{answer}"
        );
        let port = header(&answer, "m=audio ")
            .split_whitespace()
            .next()
            .unwrap();
        media.connect(format!("127.0.0.1:{port}")).unwrap();
        signal
            .send(
                request("ACK", "9751", "hold", "")
                    .replace("1 ACK", &format!("{seq} ACK"))
                    .as_bytes(),
            )
            .unwrap();
        for n in 1..=16 {
            send_audio(&media, 0, 0x80, n);
            assert_eq!(listener.recv(&mut buf).unwrap(), 172);
            if n > 12 {
                assert_eq!(buf[12] == 0x80, receive, "{remote} ingress");
            }
        }
        media
            .set_read_timeout(Some(Duration::from_millis(80)))
            .unwrap();
        if send {
            assert_eq!(media.recv(&mut buf).unwrap(), 172)
        } else {
            assert!(matches!(
                media.recv(&mut buf).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ))
        }
        let status = b.request("GET", "/api/pbx/call/hold", "");
        assert!(
            status.contains(&format!("\"mediaDirection\":\"{local}\"")),
            "{status}"
        );
        assert!(
            b.request("GET", "/api/rooms/751", "")
                .contains("\"participants\":2")
        );
    }
}

#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn dtmf_is_negotiated_deduplicated_and_private_to_the_dialog() {
    let b = Bridge::start();
    let admin = Bridge::start();
    let signal = socket();
    signal.connect(&b.sip).unwrap();
    let media = socket();
    let sdp = offer(&media, 0).replace("RTP/AVP 0", "RTP/AVP 0 109")
        + "a=rtpmap:109 telephone-event/8000\r\na=fmtp:109 0-11\r\n";
    let id = "keypad";
    signal
        .send(request("INVITE", "9752", id, &sdp).as_bytes())
        .unwrap();
    let answer = recv(&signal);
    assert!(
        answer.contains("RTP/AVP 0 109") && answer.contains("a=fmtp:109 0-11"),
        "{answer}"
    );
    let dest = header(&answer, "To:");
    media
        .connect(format!(
            "127.0.0.1:{}",
            header(&answer, "m=audio ")
                .split_whitespace()
                .next()
                .unwrap()
        ))
        .unwrap();
    signal
        .send(request("ACK", "9752", id, "").as_bytes())
        .unwrap();
    let (_other, listener) = join(&b, "9752", "listen", 0);
    let mut data = [0; 512];
    for (seq, digit) in [10u8, 10, 10, 6, 6, 6, 10, 6].into_iter().enumerate() {
        let stamp = if digit == 10 { 5 } else { 10 };
        let mut event = [
            0x80, 109, 0, seq as u8, 0, 0, stamp, 0, 0, 0, 0, 1, digit, 0x8a, 3, 32,
        ];
        if seq == 0 {
            event[1] |= 128;
        }
        media.send(&event).unwrap();
    }
    let status = || admin.request("GET", "/api/pbx/call/keypad", "");
    for seq in 8..26 {
        send_audio(&media, 0, 0x80, seq);
        listener.recv(&mut data).unwrap();
        if seq > 20 {
            assert_eq!(data[12], 0xff);
        }
    }
    assert!(status().contains("\"selfMuted\":true"));
    let info = |n: u8, digit: &str, to: &str| {
        let req = request(
            "INFO",
            "9752",
            id,
            &format!("Signal={digit}\r\nDuration=100\r\n"),
        )
        .replace("application/sdp", "application/dtmf-relay")
        .replace("<sip:9752@localhost>", to)
        .replace("1 INFO", &format!("{n} INFO"));
        signal.send(req.as_bytes()).unwrap();
        recv(&signal)
    };
    assert!(info(2, "*", "<sip:9752@localhost>;tag=fake").starts_with("SIP/2.0 481"));
    assert!(info(2, "?", dest).starts_with("SIP/2.0 400"));
    assert!(info(3, "*", dest).starts_with("SIP/2.0 200"));
    for _ in 0..2 {
        assert!(info(4, "6", dest).starts_with("SIP/2.0 200"));
    }
    assert!(info(3, "*", dest).starts_with("SIP/2.0 500"));
    for seq in 26..45 {
        send_audio(&media, 0, 0x80, seq);
        listener.recv(&mut data).unwrap();
        if seq > 39 {
            assert_eq!(data[12], 0x80);
        }
    }
    assert!(status().contains("\"selfMuted\":false"));
    let send = |digit: &str| {
        admin.request(
            "POST",
            "/api/pbx/call/keypad/dtmf",
            &format!(r#"{{"digit":"{digit}"}}"#),
        )
    };
    assert!(send("A").starts_with("HTTP/1.1 409"));
    assert!(send("17").starts_with("HTTP/1.1 400"));
    assert!(send("#").starts_with("HTTP/1.1 202"));
    let mut events = vec![];
    for _ in 0..100 {
        let n = media.recv(&mut data).unwrap();
        if data[1] & 127 == 109 {
            assert_eq!(n, 16);
            events.push(data[..16].to_vec());
            if events.len() == 7 {
                break;
            }
        }
    }
    assert_eq!(events.len(), 7);
    for (i, event) in events.iter().enumerate() {
        assert_eq!(&event[4..12], &events[0][4..12]);
        assert_eq!(event[1] & 128 != 0, i == 0);
        assert_eq!(event[12], 11);
        assert_eq!(event[13] & 128 != 0, i >= 4);
        assert_eq!(
            u16::from_be_bytes([event[14], event[15]]),
            160 * (1 + i as u16).min(5)
        );
    }
}

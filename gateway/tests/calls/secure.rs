use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{fs, sync::Arc};
use tokio_rustls::rustls::{self, ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use webrtc_srtp::{
    context::Context, option::srtp_replay_protection, protection_profile::ProtectionProfile,
};

type Flow = StreamOwned<ClientConnection, TcpStream>;

fn message(flow: &mut Flow) -> String {
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        let mut ch = [0; 1];
        flow.read_exact(&mut ch).unwrap();
        bytes.push(ch[0]);
        assert!(bytes.len() < 16384);
    }
    let mut headers = String::from_utf8(bytes).unwrap();
    let mut body = vec![0; header(&headers, "Content-Length:").parse().unwrap()];
    flow.read_exact(&mut body).unwrap();
    headers.push_str(std::str::from_utf8(&body).unwrap());
    headers
}
fn send(flow: &mut Flow, method: &str, ext: &str, id: &str, body: &str) {
    let data = request(method, ext, id, body)
        .replace("sip:", "sips:")
        .replace("SIP/2.0/UDP", "SIP/2.0/TLS");
    for chunk in data.as_bytes().chunks(89) {
        flow.write_all(chunk).unwrap();
    }
}
fn secure_offer(socket: &UdpSocket, key: &[u8; 30]) -> String {
    format!(
        "{}a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:{}\r\n",
        offer(socket, 0).replace("RTP/AVP", "RTP/SAVP"),
        STANDARD.encode(key)
    )
}
fn context(key: &[u8]) -> Context {
    Context::new(
        &key[..16],
        &key[16..],
        ProtectionProfile::Aes128CmHmacSha1_80,
        Some(srtp_replay_protection(128)),
        None,
    )
    .unwrap()
}
fn connect(socket: &UdpSocket, msg: &str) -> Context {
    let media = header(msg, "m=audio ");
    assert!(media.contains("RTP/SAVP 0"));
    let port = media
        .split_ascii_whitespace()
        .next()
        .unwrap()
        .parse::<u16>()
        .unwrap();
    socket.connect(("127.0.0.1", port)).unwrap();
    context(
        &STANDARD
            .decode(header(msg, "a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:"))
            .unwrap(),
    )
}

fn cluster<const N: usize>() -> ([Bridge; N], impl Fn(&Bridge, bool) -> Flow) {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let dir = std::env::temp_dir().join(format!("rtp-certs-{}", rand::random::<u128>()));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("certificate.pem"), cert.pem()).unwrap();
    fs::write(dir.join("key.pem"), signing_key.serialize_pem()).unwrap();
    let servers = std::array::from_fn(|_| Bridge::configured(None, Some(&dir)));
    fs::remove_dir_all(dir).unwrap();
    let new_flow = move |bridge: &Bridge, auth| {
        let mut roots = RootCertStore::empty();
        roots.add(cert.der().clone()).unwrap();
        let settings = ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots);
        let config = if auth {
            settings
                .with_client_auth_cert(
                    vec![cert.der().clone()],
                    rustls::pki_types::PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
                )
                .unwrap()
        } else {
            settings.with_no_client_auth()
        };
        let client =
            ClientConnection::new(Arc::new(config), "localhost".try_into().unwrap()).unwrap();
        let socket = TcpStream::connect(&bridge.sip).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        StreamOwned::new(client, socket)
    };
    (servers, new_flow)
}

#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn mutual_tls_binds_calls_to_registered_flow_and_protects_audio() {
    let ([bridge], new_flow) = cluster();
    let mut anonymous = new_flow(&bridge, false);
    let options = request("OPTIONS", "6001", "anonymous", "").replace("SIP/2.0/UDP", "SIP/2.0/TLS");
    let result = anonymous
        .write_all(options.as_bytes())
        .and_then(|_| anonymous.read(&mut [0; 1]));
    match result {
        Ok(n) => assert_eq!(n, 0),
        Err(error) => assert!(!matches!(
            error.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
        )),
    }
    let mut caller = new_flow(&bridge, true);
    caller.write_all(b"\r\n").unwrap();
    caller.write_all(b"\r\n").unwrap();
    let mut pong = [0; 2];
    caller.read_exact(&mut pong).unwrap();
    assert_eq!(pong, *b"\r\n");
    let a = socket();
    send(&mut caller, "INVITE", "9125", "plaintext", &offer(&a, 0));
    assert!(message(&mut caller).starts_with("SIP/2.0 488"));
    let key_a = rand::random::<[u8; 30]>();
    let body = secure_offer(&a, &key_a);
    send(&mut caller, "INVITE", "9125", "secure-caller", &body);
    let answer = message(&mut caller);
    assert!(answer.starts_with("SIP/2.0 200"));
    let mut original = connect(&a, &answer);
    send(&mut caller, "ACK", "9125", "secure-caller", "");
    let rekey = request("INVITE", "9125", "secure-caller", &body)
        .replace("1 INVITE", "2 INVITE")
        .replace("SIP/2.0/UDP", "SIP/2.0/TLS")
        .replace("sip:", "sips:");
    caller.write_all(rekey.as_bytes()).unwrap();
    assert!(message(&mut caller).starts_with("SIP/2.0 488"));

    let mut packet = [0; 512];
    let n = a.recv(&mut packet).unwrap();
    original.decrypt_rtp(&packet[..n]).unwrap();
    let a = socket();
    let key_a = rand::random::<[u8; 30]>();
    let update = request("INVITE", "9125", "secure-caller", &secure_offer(&a, &key_a))
        .replace("1 INVITE", "3 INVITE")
        .replace("SIP/2.0/UDP", "SIP/2.0/TLS")
        .replace("sip:", "sips:");
    caller.write_all(update.as_bytes()).unwrap();
    let updated = message(&mut caller);
    assert!(updated.starts_with("SIP/2.0 200"));
    assert_eq!(header(&updated, "To:"), header(&answer, "To:"));
    assert!(header(&updated, "a=crypto:") != header(&answer, "a=crypto:"));
    let mut rx_a = connect(&a, &updated);
    let ack = request("ACK", "9125", "secure-caller", "")
        .replace("1 ACK", "3 ACK")
        .replace("SIP/2.0/UDP", "SIP/2.0/TLS")
        .replace("sip:", "sips:");
    caller.write_all(ack.as_bytes()).unwrap();
    let mut callee = new_flow(&bridge, true);
    send(&mut callee, "REGISTER", "6001", "reg-secure", "");
    assert!(message(&mut callee).starts_with("SIP/2.0 200"));
    let dial = r#"{"extension":"6001","roomId":"125"}"#;
    assert!(
        bridge
            .request("POST", "/api/pbx/call", dial)
            .starts_with("HTTP/1.1 202")
    );
    let invite = message(&mut callee);
    assert!(invite.starts_with("INVITE sips:6001@") && invite.contains("Via: SIP/2.0/TLS"));
    let b = socket();
    let mut rx_b = connect(&b, &invite);
    let key_b = rand::random::<[u8; 30]>();
    let body = secure_offer(&b, &key_b);
    write!(callee,"SIP/2.0 200 OK\r\nVia: {}\r\nFrom: {}\r\nTo: {};tag=desk\r\nCall-ID: {}\r\nCSeq: 1 INVITE\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{body}",
        header(&invite,"Via:"),header(&invite,"From:"),header(&invite,"To:"),header(&invite,"Call-ID:"),body.len()).unwrap();
    assert!(message(&mut callee).starts_with("ACK sips:"));
    let mut tx_a = context(&key_a);
    let mut tx_b = context(&key_b);
    let mut heard = [false; 2];
    for seq in 0..20 {
        for (socket, code, tx) in [(&a, 0x90, &mut tx_a), (&b, 0x91, &mut tx_b)] {
            let mut plain = [code; 172];
            plain[..12].copy_from_slice(&[0x80, 0, 0, seq, 0, 0, 0, 0, 0, 0, 0, 1]);
            socket.send(&tx.encrypt_rtp(&plain).unwrap()).unwrap();
        }
        for (i, (socket, code, rx)) in [(&a, 0x91, &mut rx_a), (&b, 0x90, &mut rx_b)]
            .into_iter()
            .enumerate()
        {
            let mut packet = [0; 512];
            let len = socket.recv(&mut packet).unwrap();
            assert_eq!(len, 182);
            let decoded = rx.decrypt_rtp(&packet[..len]).unwrap();
            heard[i] |= decoded[12..] == [code; 160];
        }
    }
    assert_eq!(heard, [true, true]);
    drop(callee);
    for _ in 0..50 {
        if bridge
            .request("GET", "/api/rooms/125", "")
            .contains("\"participants\":1")
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        bridge
            .request("GET", "/api/rooms/125", "")
            .contains("\"participants\":1")
    );
    assert!(
        bridge
            .request("POST", "/api/pbx/call", dial)
            .starts_with("HTTP/1.1 404")
    );
    send(&mut caller, "BYE", "9125", "secure-caller", "");
    assert!(message(&mut caller).starts_with("SIP/2.0 200"));
}

#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn authenticated_reinvite_recovers_a_crashed_gateway_without_a_second_seat() {
    let ([mut old, mut next, mut rival, observer], flow) = cluster();
    let mut original = flow(&old, true);
    let first = socket();
    let key = rand::random::<[u8; 30]>();
    send(
        &mut original,
        "INVITE",
        "9129",
        "tls-resume",
        &secure_offer(&first, &key),
    );
    let answer = message(&mut original);
    assert!(answer.starts_with("SIP/2.0 200"));
    let local = header(&answer, "To:");
    send(&mut original, "ACK", "9129", "tls-resume", "");
    let mut replacement = flow(&next, true);
    let second = socket();
    let fresh = rand::random::<[u8; 30]>();
    let make = |method: &str, seq: u32, tag: &str, body: &str| {
        request(method, "9129", "tls-resume", body)
            .replace("sip:", "sips:")
            .replace("SIP/2.0/UDP", "SIP/2.0/TLS")
            .replace("To: <sips:9129@localhost>", &format!("To: {tag}"))
            .replace("CSeq: 1 ", &format!("CSeq: {seq} "))
    };
    let renew = make("INVITE", 2, local, &secure_offer(&second, &fresh));
    let exchange = |stream: &mut Flow, request: &str| {
        stream.write_all(request.as_bytes()).unwrap();
        message(stream)
    };
    let path = "/api/pbx/call/tls-resume";
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !observer
        .request("GET", path, "")
        .contains("\"state\":\"answered\"")
    {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        observer
            .request(
                "POST",
                "/api/rooms/129/configure",
                r#"{"userId":"sip:tls-resume","audio":{"muted":true}}"#
            )
            .starts_with("HTTP/1.1 200")
    );
    assert!(exchange(&mut replacement, &renew).starts_with("SIP/2.0 491"));
    let crash = |bridge: &mut Bridge| {
        bridge.child.kill().unwrap();
        bridge.child.wait().unwrap();
        // Wait for the owner to lose its lease, before seat expiry.
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while !observer
            .request("GET", path, "")
            .starts_with("HTTP/1.1 404")
        {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    crash(&mut old);
    // An unrelated initial INVITE cannot reuse the ID during recovery,
    // even if it targets another room and the old route is no longer live.
    send(
        &mut replacement,
        "INVITE",
        "9130",
        "tls-resume",
        &secure_offer(&second, &fresh),
    );
    assert!(message(&mut replacement).starts_with("SIP/2.0 482"));
    for (invalid, status) in [
        (
            make(
                "INVITE",
                2,
                "<sips:9129@localhost>;tag=wrong",
                &secure_offer(&second, &fresh),
            ),
            "481",
        ),
        (
            make("INVITE", 1, local, &secure_offer(&second, &fresh)),
            "500",
        ),
        (
            make("INVITE", 2, local, &secure_offer(&second, &key)),
            "488",
        ),
    ] {
        let response = exchange(&mut replacement, &invalid);
        assert!(
            response.starts_with(&format!("SIP/2.0 {status}")),
            "unexpected status {:?}",
            response.lines().next()
        );
    }
    // Two healthy nodes observe the same expired lease. Only one may
    // claim the original member, even when both requests pass validation.
    let mut contender = flow(&rival, true);
    send(&mut contender, "OPTIONS", "9129", "probe", "");
    assert!(message(&mut contender).starts_with("SIP/2.0 200"));
    replacement.write_all(renew.as_bytes()).unwrap();
    contender.write_all(renew.as_bytes()).unwrap();
    let mut response = message(&mut replacement);
    let mut other = message(&mut contender);
    if other.starts_with("SIP/2.0 200") {
        std::mem::swap(&mut replacement, &mut contender);
        std::mem::swap(&mut response, &mut other);
        std::mem::swap(&mut next, &mut rival);
    }
    assert!(
        other.starts_with("SIP/2.0 481") || other.starts_with("SIP/2.0 491"),
        "{:?}",
        other.lines().next()
    );
    assert!(
        response.starts_with("SIP/2.0 200"),
        "unexpected status {:?}",
        response.lines().next()
    );
    assert_eq!(header(&response, "To:"), local);
    // A second crash between the 200 response and its ACK must preserve
    // the seat, the latest sequence, and the key already sent to that node.
    crash(&mut next);
    let mut replacement = contender;
    assert!(exchange(&mut replacement, &renew).starts_with("SIP/2.0 500"));
    let reused = make("INVITE", 3, local, &secure_offer(&second, &fresh));
    assert!(exchange(&mut replacement, &reused).starts_with("SIP/2.0 488"));
    let retry = make("INVITE", 3, local, &secure_offer(&second, &rand::random()));
    let response = exchange(&mut replacement, &retry);
    assert!(response.starts_with("SIP/2.0 200"));
    assert_eq!(header(&response, "To:"), local);
    let mut rx = connect(&second, &response);
    replacement
        .write_all(make("ACK", 3, local, "").as_bytes())
        .unwrap();
    let mut packet = [0; 512];
    let n = second.recv(&mut packet).unwrap();
    assert_eq!(rx.decrypt_rtp(&packet[..n]).unwrap().len(), 172);
    let wrong = make("BYE", 4, "<sips:9129@localhost>;tag=wrong", "");
    assert!(exchange(&mut replacement, &wrong).starts_with("SIP/2.0 481"));
    let roster = observer.request("GET", "/api/rooms/129/participants", "");
    assert!(roster.contains("\"count\":1") && roster.contains("\"audioMuted\":true"));
    assert!(
        observer
            .request("GET", path, "")
            .contains("\"state\":\"answered\"")
    );
    assert!(
        observer
            .request("DELETE", path, "")
            .starts_with("HTTP/1.1 204")
    );
    assert!(message(&mut replacement).starts_with("BYE sips:"));
    assert!(exchange(&mut replacement, &renew).starts_with("SIP/2.0 481"));
}

#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn authenticated_registration_restarts_media_without_phone_redial() {
    verify_takeover(None, 0);
}

#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn pre_registered_standby_waits_for_the_live_owner_before_offering() {
    verify_takeover(Some(1100), 0);
}

#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn pre_registered_standby_detects_a_crash_between_directory_scans() {
    verify_takeover(Some(1200), 0);
}

#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn takeover_retries_one_pending_reinvite_without_losing_the_seat() {
    verify_takeover(Some(1100), 1);
}

#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn second_pending_reinvite_releases_the_seat_and_stops_retrying() {
    verify_takeover(Some(1100), 2);
}

fn verify_takeover(warm_ms: Option<u64>, conflicts: u8) {
    let ([mut old, next], flow) = cluster();
    let mut original = flow(&old, true);
    let media = socket();
    let old_key = rand::random();
    let call = request("INVITE", "9137", "auto", &secure_offer(&media, &old_key))
        .replace("SIP/2.0/UDP", "SIP/2.0/TLS")
        .replace("sip:", "sips:")
        .replace("From: <", "From: \"Private Name\" <")
        .replace(";tag=abc", ";tag=abc;x-private=opaque");
    original.write_all(call.as_bytes()).unwrap();
    let answer = message(&mut original);
    assert!(answer.starts_with("SIP/2.0 200"));
    send(&mut original, "ACK", "9137", "auto", "");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !next
        .request("GET", "/api/pbx/call/auto", "")
        .contains("\"state\":\"answered\"")
    {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        next.request(
            "POST",
            "/api/rooms/137/configure",
            r#"{"userId":"sip:auto","audio":{"muted":true}}"#
        )
        .starts_with("HTTP/1.1 200")
    );
    let register = || {
        let mut phone = flow(&next, true);
        send(&mut phone, "REGISTER", "6001", "auto-registration", "");
        assert!(message(&mut phone).starts_with("SIP/2.0 200"));
        phone
    };
    let mut standby = warm_ms.map(|_| register());
    if let (Some(phone), Some(ms)) = (standby.as_mut(), warm_ms) {
        // Force a round trip after at least one recovery check. If the
        // standby steals a live dialog, the next message will be an INVITE.
        std::thread::sleep(Duration::from_millis(ms));
        send(phone, "OPTIONS", "6001", "still-live", "");
        assert!(message(phone).starts_with("SIP/2.0 200"));
        assert!(
            old.request("GET", "/api/pbx/call/auto", "")
                .contains("\"state\":\"answered\"")
        );
    }
    // A clocked silence packet is insufficient evidence of audio recovery.
    // Keep another endpoint sending known G.711 samples across the crash.
    let mut speaker = flow(&next, true);
    let source = socket();
    let key = rand::random();
    send(
        &mut speaker,
        "INVITE",
        "9137",
        "speaker",
        &secure_offer(&source, &key),
    );
    let response = message(&mut speaker);
    assert!(response.starts_with("SIP/2.0 200"));
    connect(&source, &response);
    send(&mut speaker, "ACK", "9137", "speaker", "");
    let (stop, control) = std::sync::mpsc::channel::<()>();
    let sender = std::thread::spawn(move || {
        let mut tx = context(&key);
        let mut packet = [0x90; 172];
        packet[..12].copy_from_slice(&[0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        for seq in 1u16..=600 {
            packet[2..4].copy_from_slice(&seq.to_be_bytes());
            packet[4..8].copy_from_slice(&(u32::from(seq) * 160).to_be_bytes());
            source.send(&tx.encrypt_rtp(&packet).unwrap()).unwrap();
            if !matches!(
                control.recv_timeout(Duration::from_millis(20)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                break;
            }
        }
    });
    let hear = |socket: &UdpSocket, rx: &mut Context| {
        let mut packet = [0; 512];
        for _ in 0..100 {
            let n = socket.recv(&mut packet).unwrap();
            if rx.decrypt_rtp(&packet[..n]).unwrap()[12..] == [0x90; 160] {
                return;
            }
        }
        panic!("no speaker audio");
    };
    hear(&media, &mut connect(&media, &answer));
    let crash = std::time::Instant::now();
    old.child.kill().unwrap();
    old.child.wait().unwrap();
    let mut phone = standby.unwrap_or_else(register);
    phone
        .sock
        .set_read_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    // The phone only registers. The replacement gateway must originate
    // the new offer on the existing dialog after fencing the dead owner.
    let invite = message(&mut phone);
    let offer_delay = crash.elapsed();
    assert!(invite.starts_with("INVITE sips:6001@"));
    assert_eq!(header(&invite, "Call-ID:"), "auto");
    assert_eq!(header(&invite, "To:"), "<sips:6001@localhost>;tag=abc");
    assert_eq!(header(&invite, "From:"), header(&answer, "To:"));
    let mut invite = invite;
    for attempt in 0..conflicts {
        let seq = header(&invite, "CSeq:")
            .strip_suffix(" INVITE")
            .unwrap()
            .parse::<u32>()
            .unwrap();
        let pending = format!(
            "SIP/2.0 491 Request Pending\r\nVia: {}\r\nFrom: {}\r\nTo: {}\r\nCall-ID: auto\r\nCSeq: {seq} INVITE\r\nContent-Length: 0\r\n\r\n",
            header(&invite, "Via:"),
            header(&invite, "From:"),
            header(&invite, "To:")
        );
        if attempt == 0 {
            // An unrelated transaction on the same TLS flow must not
            // consume the sole retry, even when CSeq and tags match.
            let unrelated = pending.replace("branch=z9hG4bK", "branch=z9hG4bKstale");
            assert_ne!(pending, unrelated);
            phone.write_all(unrelated.as_bytes()).unwrap();
        }
        phone.write_all(pending.as_bytes()).unwrap();
        let ack = message(&mut phone);
        assert!(ack.starts_with("ACK sips:"));
        assert_eq!(header(&ack, "CSeq:"), format!("{seq} ACK"));
        assert_eq!(header(&ack, "Via:"), header(&invite, "Via:"));
        if attempt == 1 {
            let end = std::time::Instant::now() + Duration::from_secs(3);
            loop {
                let roster = next.request("GET", "/api/rooms/137/participants", "");
                let active = next.request("GET", "/api/pbx/call/auto", "");
                if roster.contains("\"count\":1") && active.starts_with("HTTP/1.1 404") {
                    assert!(roster.contains("sip:speaker"));
                    drop(stop);
                    sender.join().unwrap();
                    return;
                }
                assert!(
                    std::time::Instant::now() < end,
                    "second 491 retained the call or its seat"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let retry = message(&mut phone);
        assert!(retry.starts_with("INVITE sips:"));
        for field in ["Call-ID:", "From:", "To:"] {
            assert_eq!(header(&retry, field), header(&invite, field));
        }
        assert_ne!(header(&retry, "Via:"), header(&invite, "Via:"));
        assert_eq!(header(&retry, "CSeq:"), format!("{} INVITE", seq + 1));
        invite = retry;
    }
    let seq = header(&invite, "CSeq:").strip_suffix(" INVITE").unwrap();
    let audio = socket();
    let mut rx = connect(&audio, &invite);
    let body = secure_offer(&audio, &rand::random());
    write!(phone,"SIP/2.0 200 OK\r\nVia: {}\r\nFrom: {}\r\nTo: {}\r\nCall-ID: auto\r\nCSeq: {seq} INVITE\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{body}",header(&invite,"Via:"),header(&invite,"From:"),header(&invite,"To:"),body.len()).unwrap();
    let ack = message(&mut phone);
    assert!(ack.starts_with("ACK sips:"));
    assert_eq!(header(&ack, "CSeq:"), format!("{seq} ACK"));
    hear(&audio, &mut rx);
    let gap = crash.elapsed();
    drop(stop);
    sender.join().unwrap();
    eprintln!("SIP takeover offer={offer_delay:?} first_decrypted_speech={gap:?}");
    if warm_ms.is_some() {
        assert!(
            offer_delay < Duration::from_millis(180),
            "slow standby offer: {offer_delay:?}"
        );
    }
    assert!(
        gap < Duration::from_secs(if conflicts > 0 { 4 } else { 2 }),
        "takeover waited for the full lease: {gap:?}"
    );
    let participants = next.request("GET", "/api/rooms/137/participants", "");
    assert!(participants.contains("\"audioMuted\":true") && participants.contains("\"count\":2"));
    assert!(
        next.request("DELETE", "/api/pbx/call/auto", "")
            .starts_with("HTTP/1.1 204")
    );
    assert!(message(&mut phone).starts_with("BYE sips:"));
}

#[test]
#[ignore = "requires isolated PostgreSQL and a running rtp-media"]
fn encrypted_telephone_events_reject_tamper_and_replays_and_survive_hold() {
    let ([bridge], flow) = cluster();
    let mut phone = flow(&bridge, true);
    let socket = socket();
    let key = rand::random();
    let sdp = secure_offer(&socket, &key).replace("RTP/SAVP 0", "RTP/SAVP 0 114")
        + "a=rtpmap:114 telephone-event/8000\r\n";
    send(&mut phone, "INVITE", "9753", "secure-keypad", &sdp);
    let answer = message(&mut phone);
    assert!(answer.contains("a=rtpmap:114 telephone-event/8000"));
    let mut rx = connect(&socket, &answer);
    send(&mut phone, "ACK", "9753", "secure-keypad", "");
    let mut data = [0; 512];
    let n = socket.recv(&mut data).unwrap();
    rx.decrypt_rtp(&data[..n]).unwrap();
    let mut tx = context(&key);
    let events = [10, 6].map(|k| {
        let (seq, stamp) = if k == 10 { (1, 4) } else { (2, 8) };
        tx.encrypt_rtp(&[
            0x80, 114, 0, seq, 0, 0, stamp, 0, 0, 0, 0, 1, k, 0x8a, 3, 32,
        ])
        .unwrap()
    });
    let status = || bridge.request("GET", "/api/pbx/call/secure-keypad", "");
    socket.send(&events[0]).unwrap();
    let mut bad = events[1].to_vec();
    bad[12] ^= 1;
    socket.send(&bad).unwrap();
    std::thread::sleep(Duration::from_millis(180));
    assert!(status().contains("\"selfMuted\":false"));
    socket.send(&events[1]).unwrap();
    for event in &events {
        socket.send(event).unwrap();
    }
    std::thread::sleep(Duration::from_millis(220));
    assert!(status().contains("\"selfMuted\":true"));
    assert!(
        bridge
            .request(
                "POST",
                "/api/pbx/call/secure-keypad/dtmf",
                r#"{"digit":"9"}"#
            )
            .starts_with("HTTP/1.1 202")
    );
    let mut count = 0;
    for _ in 0..60 {
        let n = socket.recv(&mut data).unwrap();
        let packet = rx.decrypt_rtp(&data[..n]).unwrap();
        if packet[1] & 127 == 114 {
            assert_eq!(packet.len(), 16);
            assert_eq!(packet[12], 9);
            count += 1;
            if count == 7 {
                break;
            }
        }
    }
    assert_eq!(count, 7);
    let hold = secure_offer(&socket, &rand::random()) + "a=inactive\r\n";
    let change = request("INVITE", "9753", "secure-keypad", &hold)
        .replace("1 INVITE", "2 INVITE")
        .replace("SIP/2.0/UDP", "SIP/2.0/TLS")
        .replace("sip:", "sips:");
    phone.write_all(change.as_bytes()).unwrap();
    assert!(message(&mut phone).contains("a=inactive"));
    std::thread::sleep(Duration::from_millis(80));
    assert!(status().contains("\"selfMuted\":true"));
    assert!(
        bridge
            .request(
                "POST",
                "/api/pbx/call/secure-keypad/dtmf",
                r#"{"digit":"9"}"#
            )
            .starts_with("HTTP/1.1 409")
    );
}

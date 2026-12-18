//! Two real str0m peers on a simulated clock. Delay/drop SRTP after
//! encryption so ICE, DTLS and the receive reorder queue stay in the test.
use super::*;
use str0m::media::{Direction, MediaKind};

#[test]
fn an_isolated_loss_does_not_delay_playout_by_a_whole_reorder_window() {
    str0m::crypto::from_feature_flags().install_process_default();
    let mut now = Instant::now();
    let local: SocketAddr = "127.0.0.1:43100".parse().unwrap();
    let remote: SocketAddr = "127.0.0.1:43101".parse().unwrap();
    let mut client = RtcConfig::new()
        .clear_codecs()
        .enable_opus(true, false)
        .build(now);
    let mut server = audio_config(true).build(now);
    for (rtc, address) in [(&mut client, local), (&mut server, remote)] {
        rtc.add_local_candidate(Candidate::host(address, "udp").unwrap())
            .unwrap();
    }
    let mut change = client.sdp_api();
    let mid = change.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
    let (offer, pending) = change.apply().unwrap();
    let answer = server.sdp_api().accept_offer(offer).unwrap();
    client.sdp_api().accept_answer(pending, answer).unwrap();
    let mut encoder =
        opus::Encoder::new(48000, opus::Channels::Mono, opus::Application::Audio).unwrap();
    let mut sent = 0;
    let mut received = vec![];
    let mut delayed = None;
    let mut next = now;
    let mut packets = 0;
    for _ in 0..5000 {
        for uplink in [true, false] {
            let (sender, receiver, source, destination) = if uplink {
                (&mut client, &mut server, local, remote)
            } else {
                (&mut server, &mut client, remote, local)
            };
            loop {
                match sender.poll_output().unwrap() {
                    Output::Timeout(t) => {
                        if now >= t {
                            sender.handle_input(Input::Timeout(now)).unwrap();
                        }
                        break;
                    }
                    Output::Transmit(tx) => {
                        let bytes = &tx.contents;
                        if source == local
                            && bytes.len() >= 12
                            && bytes[0] >> 6 == 2
                            && !(192..=223).contains(&bytes[1])
                        {
                            packets += 1;
                            match packets {
                                6 => {
                                    delayed = Some(bytes.to_vec());
                                    continue;
                                }
                                12 | 32 => continue,
                                _ => {}
                            }
                        }
                        let mut deliver = |p: &[u8]| {
                            let pkt = Receive {
                                proto: Protocol::Udp,
                                source,
                                destination,
                                contents: p.try_into().unwrap(),
                            };
                            receiver.handle_input(Input::Receive(now, pkt)).unwrap();
                        };
                        deliver(bytes);
                        if packets == 7
                            && let Some(previous) = delayed.take()
                        {
                            deliver(&previous);
                        }
                    }
                    Output::Event(Event::MediaData(data)) => {
                        received.push((data.seq_range.start().as_u16(), now))
                    }
                    _ => {}
                }
            }
        }
        if sent < 33 && client.is_connected() && server.is_connected() && now >= next {
            let writer = client.writer(mid).unwrap();
            let pt = writer.payload_params().next().unwrap().pt();
            let data = encoder.encode_vec(&[500; 960], 1275).unwrap();
            writer
                .write(pt, now, MediaTime::from_millis(sent * 20), data)
                .unwrap();
            sent += 1;
            next = now + Duration::from_millis(20);
        }
        if received.len() == 31 {
            break;
        }
        now += Duration::from_millis(1);
    }
    assert_eq!(packets, 33);
    assert_eq!(received.len(), 31);
    let first = received[0].0;
    let seq: Vec<_> = received
        .iter()
        .map(|(seq, _)| seq.wrapping_sub(first))
        .collect();
    assert_eq!(
        seq,
        (0..33)
            .filter(|n| ![11, 31].contains(n))
            .collect::<Vec<_>>()
    );
    let max = received.windows(2).map(|w| w[1].1 - w[0].1).max().unwrap();
    assert!(
        max <= Duration::from_millis(82),
        "longest delivery gap {max:?}"
    );
}

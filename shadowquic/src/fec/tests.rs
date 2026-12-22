use std::{sync::Arc, time::Duration};

use bytes::Bytes;
use tokio::{sync::mpsc, time::Instant};

use crate::{
    UdpRecv, UdpSend, UdpSendExt,
    fec::{
        FEC_HEADER_LEN, FecConfig, FecDecodeRecv, FecDecodeSend, FecEncodeRecv, FecEncodeSend,
        FecStats, MAX_BLOCK_ID, ReedSolomonCodebook,
        codec::{MultiAddrFecDecoder, MultiAddrFecEncoder},
        effective_parity_count,
        reed_solomon::{gf_div, gf_inv, gf_mul},
    },
    msgs::socks5::SocksAddr,
};

#[test]
fn gf256_satisfies_field_identities() {
    for a in 0..=255u8 {
        assert_eq!(gf_mul(a, 0), 0);
        assert_eq!(gf_mul(0, a), 0);
        assert_eq!(gf_mul(a, 1), a);
        assert_eq!(gf_mul(1, a), a);
        if a != 0 {
            let inv = gf_inv(a);
            assert_ne!(inv, 0);
            assert_eq!(gf_mul(a, inv), 1);
            assert_eq!(gf_div(a, a), 1);
        }
        for b in 0..=255u8 {
            assert_eq!(gf_mul(a, b), gf_mul(b, a));
            if b != 0 {
                assert_eq!(gf_mul(gf_div(a, b), b), a);
            }
        }
    }
    // Check distributivity on a grid of triples.
    for a in (0..=255u8).step_by(7) {
        for b in (0..=255u8).step_by(11) {
            for c in (0..=255u8).step_by(13) {
                assert_eq!(gf_mul(a, b ^ c), gf_mul(a, b) ^ gf_mul(a, c));
            }
        }
    }
}

#[test]
fn effective_parity_formula_matches_spec() {
    // RS(255, 233): n - k = 22
    assert_eq!(effective_parity_count(255, 233, 1), 1);
    assert_eq!(effective_parity_count(255, 233, 10), 1); // ceil(220 / 233) = 1
    assert_eq!(effective_parity_count(255, 233, 11), 2); // ceil(242 / 233) = 2
    assert_eq!(effective_parity_count(255, 233, 233), 22);

    // High redundancy RS(10, 4): n - k = 6 > k
    assert_eq!(effective_parity_count(10, 4, 1), 2); // ceil(6 / 4) = 2
    assert_eq!(effective_parity_count(10, 4, 2), 3); // ceil(12 / 4) = 3
    assert_eq!(effective_parity_count(10, 4, 3), 5); // ceil(18 / 4) = 5
    assert_eq!(effective_parity_count(10, 4, 4), 6); // ceil(24 / 4) = 6
}

#[test]
fn header_layout_matches_source_and_parity_spec() {
    let codebook = Arc::new(ReedSolomonCodebook::new(6, 4).unwrap());
    let mut encoder = MultiAddrFecEncoder::new(codebook, Duration::from_millis(10));
    let addr: SocksAddr = "127.0.0.1:8080".parse().unwrap();
    let target_block_id = 0xAB_CDEF_0123;
    encoder.set_next_block_id(&addr, target_block_id);

    let now = Instant::now();
    let p0 = Bytes::from_static(b"hello");
    let p1 = Bytes::from_static(b"world!!");

    let out0 = encoder.encode(p0.clone(), &addr, now).unwrap();
    assert_eq!(out0.len(), 1);
    assert!(!out0[0].is_parity);
    let src0 = &out0[0].bytes;
    assert_eq!(src0.len(), FEC_HEADER_LEN + p0.len());
    assert_eq!(src0[0], 0); // RESERVED = 0
    assert_eq!(src0[1], 0); // SYMBOL_ID = 0
    assert_eq!(&src0[2..7], &[0xAB, 0xCD, 0xEF, 0x01, 0x23]); // u40 BLOCK_ID
    assert_eq!(u16::from_be_bytes([src0[7], src0[8]]), p0.len() as u16);
    assert_eq!(&src0[9..], &p0[..]);

    let out1 = encoder.encode(p1.clone(), &addr, now).unwrap();
    assert_eq!(out1.len(), 1);
    assert!(!out1[0].is_parity);
    assert_eq!(out1[0].bytes[1], 1); // SYMBOL_ID = 1

    // Flush partial block with K_EFF = 2 -> m_eff = max(1, ceil(2 * 2 / 4)) = 1
    let parities = encoder.flush_expired(now + Duration::from_millis(10));
    assert_eq!(parities.len(), 1);
    let (par0_enc, par_addr) = &parities[0];
    assert!(par0_enc.is_parity);
    let par0 = &par0_enc.bytes;
    assert_eq!(par_addr, &addr);
    assert_eq!(par0.len(), FEC_HEADER_LEN + p1.len());
    assert_eq!(par0[0], 2); // K_EFF = 2
    assert_eq!(par0[1], 4); // SYMBOL_ID = k = 4
    assert_eq!(&par0[2..7], &[0xAB, 0xCD, 0xEF, 0x01, 0x23]);
    // Row 0 of normalized Cauchy parity matrix is pure XOR, so LEN is p0.len() ^ p1.len().
    assert_eq!(
        u16::from_be_bytes([par0[7], par0[8]]),
        (p0.len() as u16) ^ (p1.len() as u16)
    );
}

#[test]
fn recovers_variable_length_and_empty_packets_across_loss_patterns() {
    let codebook = Arc::new(ReedSolomonCodebook::new(10, 6).unwrap());
    let mut encoder = MultiAddrFecEncoder::new(codebook.clone(), Duration::from_millis(10));
    let mut decoder = MultiAddrFecDecoder::new(codebook);
    let addr: SocksAddr = "1.1.1.1:53".parse().unwrap();
    let now = Instant::now();

    let originals = vec![
        Bytes::new(), // 0-byte UDP packet
        Bytes::from_static(b"short"),
        Bytes::from((0..1200).map(|i| (i * 37 % 251) as u8).collect::<Vec<_>>()),
        Bytes::from_static(b"medium payload with different length"),
        Bytes::from(vec![0xFF; 513]),
        Bytes::from_static(b"x"),
    ];

    let mut wire_packets = Vec::new();
    for pkt in &originals {
        wire_packets.extend(
            encoder
                .encode(pkt.clone(), &addr, now)
                .unwrap()
                .into_iter()
                .map(|p| p.bytes),
        );
    }
    // Full block of k=6 emits 6 source + 4 parity = 10 packets immediately.
    assert_eq!(wire_packets.len(), 10);

    // Drop 4 source packets (indices 0, 2, 4, 5: empty, longest 1200B, 513B, 1B) and deliver out of order!
    let delivery_order = [9, 3, 7, 1, 8, 6];
    let mut delivered = Vec::new();
    let mut total_received = 0;
    let mut total_recovered = 0;
    for idx in delivery_order {
        let out = decoder.decode(wire_packets[idx].clone(), &addr);
        total_received += out.source_received;
        total_recovered += out.source_recovered;
        delivered.extend(out.packets);
    }

    assert_eq!(total_received, 2);
    assert_eq!(total_recovered, 4);
    assert_eq!(delivered.len(), originals.len());
    // Systematic sources 3 and 1 arrived first, then missing 0, 2, 4, 5 recovered on 6th symbol.
    let mut sorted_delivered = delivered.clone();
    let mut sorted_originals = originals.clone();
    sorted_delivered.sort();
    sorted_originals.sort();
    assert_eq!(sorted_delivered, sorted_originals);

    // Late duplicate source/parity packets for the completed block must be ignored and not counted.
    for idx in [0, 2, 7, 9] {
        let dup = decoder.decode(wire_packets[idx].clone(), &addr);
        assert!(dup.packets.is_empty());
        assert_eq!(dup.source_received, 0);
        assert_eq!(dup.source_recovered, 0);
    }
}

#[test]
fn recovers_rs_255_233_full_and_shortened_blocks() {
    let codebook = Arc::new(ReedSolomonCodebook::new(255, 233).unwrap());
    let mut encoder = MultiAddrFecEncoder::new(codebook.clone(), Duration::from_millis(10));
    let mut decoder = MultiAddrFecDecoder::new(codebook);
    let addr: SocksAddr = "example.com:443".parse().unwrap();
    let now = Instant::now();

    // 1) Full block of 233 packets with maximum 22 erasures.
    let originals: Vec<Bytes> = (0..233u16)
        .map(|i| {
            let len = 20 + (i as usize * 5) % 900;
            Bytes::from(
                (0..len)
                    .map(|b| ((b + i as usize * 17) & 0xFF) as u8)
                    .collect::<Vec<_>>(),
            )
        })
        .collect();

    let mut wire = Vec::new();
    for pkt in &originals {
        wire.extend(
            encoder
                .encode(pkt.clone(), &addr, now)
                .unwrap()
                .into_iter()
                .map(|p| p.bytes),
        );
    }
    assert_eq!(wire.len(), 255);

    let lost: std::collections::HashSet<usize> = (0..22).map(|j| j * 10 + 3).collect();
    assert_eq!(lost.len(), 22);

    let mut received = Vec::new();
    for (idx, pkt) in wire.into_iter().enumerate() {
        if !lost.contains(&idx) {
            received.extend(decoder.decode(pkt, &addr).packets);
        }
    }
    assert_eq!(received.len(), 233);
    for expected in &originals {
        assert!(received.contains(expected));
    }

    // 2) Shortened block of K_EFF = 15 -> m_eff = ceil(15 * 22 / 233) = 2 parity symbols.
    let short_originals: Vec<Bytes> = (0..15u8)
        .map(|i| Bytes::from(vec![i + 1; 50 + (i as usize) * 13]))
        .collect();
    let mut short_wire = Vec::new();
    for pkt in &short_originals {
        short_wire.extend(
            encoder
                .encode(pkt.clone(), &addr, now)
                .unwrap()
                .into_iter()
                .map(|p| p.bytes),
        );
    }
    assert_eq!(short_wire.len(), 15);
    let flushed = encoder.flush_expired(now + Duration::from_millis(10));
    assert_eq!(flushed.len(), 2);
    for (p, _) in flushed {
        short_wire.push(p.bytes);
    }

    // Lose 2 source symbols (0 and 14) and recover from the 2 parity symbols.
    let mut short_received = Vec::new();
    for (idx, pkt) in short_wire.into_iter().enumerate() {
        if idx != 0 && idx != 14 {
            short_received.extend(decoder.decode(pkt, &addr).packets);
        }
    }
    assert_eq!(short_received.len(), 15);
    for expected in &short_originals {
        assert!(short_received.contains(expected));
    }
}

#[test]
fn block_id_wraps_at_2_pow_40_and_isolates_per_socks_addr() {
    let codebook = Arc::new(ReedSolomonCodebook::new(5, 3).unwrap());
    let mut encoder = MultiAddrFecEncoder::new(codebook.clone(), Duration::from_millis(10));
    let mut decoder = MultiAddrFecDecoder::new(codebook);

    let addr_a: SocksAddr = "10.0.0.1:1000".parse().unwrap();
    let addr_b: SocksAddr = "10.0.0.2:2000".parse().unwrap();
    encoder.set_next_block_id(&addr_a, MAX_BLOCK_ID);
    let now = Instant::now();

    // Block MAX_BLOCK_ID (2^40 - 1) on addr_a, interleaved with block 0 on addr_b.
    let a_block1 = [
        Bytes::from_static(b"a1-0"),
        Bytes::from_static(b"a1-1"),
        Bytes::from_static(b"a1-2"),
    ];
    let b_block0 = [
        Bytes::from_static(b"b0-0"),
        Bytes::from_static(b"b0-1"),
        Bytes::from_static(b"b0-2"),
    ];

    let mut wire_a1 = Vec::new();
    let mut wire_b0 = Vec::new();
    for i in 0..3 {
        wire_a1.extend(
            encoder
                .encode(a_block1[i].clone(), &addr_a, now)
                .unwrap()
                .into_iter()
                .map(|p| p.bytes),
        );
        wire_b0.extend(
            encoder
                .encode(b_block0[i].clone(), &addr_b, now)
                .unwrap()
                .into_iter()
                .map(|p| p.bytes),
        );
    }
    assert_eq!(&wire_a1[0][2..7], &[0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
    assert_eq!(&wire_b0[0][2..7], &[0x00, 0x00, 0x00, 0x00, 0x00]);

    // Next block on addr_a must wrap to 0!
    let a_block2 = [
        Bytes::from_static(b"a2-0"),
        Bytes::from_static(b"a2-1"),
        Bytes::from_static(b"a2-2"),
    ];
    let mut wire_a2 = Vec::new();
    for pkt in &a_block2 {
        wire_a2.extend(
            encoder
                .encode(pkt.clone(), &addr_a, now)
                .unwrap()
                .into_iter()
                .map(|p| p.bytes),
        );
    }
    assert_eq!(&wire_a2[0][2..7], &[0x00, 0x00, 0x00, 0x00, 0x00]);

    // Deliver block 0 (wrapped) BEFORE finishing block 2^40 - 1 on addr_a, with packet losses in all blocks!
    let mut out_a = Vec::new();
    let mut out_b = Vec::new();
    out_a.extend(decoder.decode(wire_a1[0].clone(), &addr_a).packets); // a1-0
    out_a.extend(decoder.decode(wire_a2[1].clone(), &addr_a).packets); // a2-1 (advances highest_block_id across wrap to 0!)
    out_a.extend(decoder.decode(wire_a2[3].clone(), &addr_a).packets); // a2 parity 0
    out_a.extend(decoder.decode(wire_a2[4].clone(), &addr_a).packets); // a2 parity 1 -> recovers a2-0, a2-2

    // Late arrival for older pre-wrap block MAX_BLOCK_ID!
    out_a.extend(decoder.decode(wire_a1[3].clone(), &addr_a).packets); // a1 parity 0
    out_a.extend(decoder.decode(wire_a1[4].clone(), &addr_a).packets); // a1 parity 1 -> recovers a1-1, a1-2

    // addr_b decodes independently on its own block 0.
    out_b.extend(decoder.decode(wire_b0[2].clone(), &addr_b).packets);
    out_b.extend(decoder.decode(wire_b0[3].clone(), &addr_b).packets);
    out_b.extend(decoder.decode(wire_b0[4].clone(), &addr_b).packets);

    for expected in a_block1.iter().chain(a_block2.iter()) {
        assert!(out_a.contains(expected), "missing {expected:?}");
    }
    assert_eq!(out_a.len(), 6);
    for expected in &b_block0 {
        assert!(out_b.contains(expected), "missing {expected:?}");
    }
    assert_eq!(out_b.len(), 3);
}

#[test]
fn malformed_packets_are_ignored_without_poisoning_decoder() {
    let codebook = Arc::new(ReedSolomonCodebook::new(6, 4).unwrap());
    let mut encoder = MultiAddrFecEncoder::new(codebook.clone(), Duration::from_millis(10));
    let mut decoder = MultiAddrFecDecoder::new(codebook);
    let addr: SocksAddr = "127.0.0.1:9999".parse().unwrap();
    let now = Instant::now();

    // Truncated packet (< 9 bytes)
    assert!(
        decoder
            .decode(Bytes::from_static(b"short"), &addr)
            .packets
            .is_empty()
    );
    // Out-of-range symbol_id (>= n = 6): [RESERVED, SYMBOL_ID, BLOCK_ID(5B), LEN(2B), PAYLOAD]
    assert!(
        decoder
            .decode(
                Bytes::from_static(&[0, 6, 0, 0, 0, 0, 0, 0, 1, b'a']),
                &addr
            )
            .packets
            .is_empty()
    );
    // Source symbol with non-zero RESERVED byte
    assert!(
        decoder
            .decode(
                Bytes::from_static(&[1, 0, 0, 0, 0, 0, 99, 0, 1, b'a']),
                &addr
            )
            .packets
            .is_empty()
    );
    // Source symbol with mismatched LEN
    assert!(
        decoder
            .decode(
                Bytes::from_static(&[0, 0, 0, 0, 0, 0, 99, 0, 5, b'a']),
                &addr
            )
            .packets
            .is_empty()
    );
    // Parity symbol with k_eff = 0 or k_eff > k
    assert!(
        decoder
            .decode(
                Bytes::from_static(&[0, 4, 0, 0, 0, 0, 99, 0, 1, b'a']),
                &addr
            )
            .packets
            .is_empty()
    );
    assert!(
        decoder
            .decode(
                Bytes::from_static(&[5, 4, 0, 0, 0, 0, 99, 0, 1, b'a']),
                &addr
            )
            .packets
            .is_empty()
    );

    // Valid single-packet block still decodes after all malformed inputs.
    let valid_src = encoder
        .encode(Bytes::from_static(b"valid"), &addr, now)
        .unwrap();
    let valid_par = encoder.flush_expired(now + Duration::from_millis(10));
    let _ = valid_src; // Drop source packet!
    let recovered = decoder.decode(valid_par[0].0.bytes.clone(), &addr);
    assert_eq!(recovered.packets, vec![Bytes::from_static(b"valid")]);
    assert_eq!(recovered.source_received, 0);
    assert_eq!(recovered.source_recovered, 1);
}

#[tokio::test(start_paused = true)]
async fn udp_send_and_recv_wrappers_flush_timeout_and_recover_lost_packets() {
    let fec = FecConfig::reed_solomon(6, 4, Duration::from_millis(10)).unwrap();
    let (wire_tx, mut wire_rx) = mpsc::channel::<(Bytes, SocksAddr)>(32);
    let (filtered_tx, filtered_rx) = mpsc::channel::<(Bytes, SocksAddr)>(32);

    // Pair 1: FecEncodeSend -> lossy wire -> FecDecodeRecv
    let encoder_send = FecEncodeSend::new(Arc::new(wire_tx), fec.clone());
    let mut decoder_recv = FecDecodeRecv::new(Box::new(filtered_rx), fec);

    let addr: SocksAddr = "8.8.8.8:53".parse().unwrap();
    assert_eq!(
        encoder_send
            .send_to(Bytes::from_static(b"query-1"), addr.clone())
            .await
            .unwrap(),
        7
    );
    assert_eq!(
        encoder_send
            .send_to(Bytes::from_static(b"query-2-longer"), addr.clone())
            .await
            .unwrap(),
        14
    );

    // Two source packets emitted immediately before flush_timeout.
    let src0 = wire_rx.recv().await.unwrap();
    let src1 = wire_rx.recv().await.unwrap();
    assert!(wire_rx.try_recv().is_err());

    // Advance virtual clock by 10ms to trigger background flush of parity symbol (m_eff = 1).
    tokio::time::advance(Duration::from_millis(11)).await;
    let parity0 = wire_rx.recv().await.unwrap();

    // Simulate losing src0; only src1 and parity0 arrive!
    let _ = src0;
    filtered_tx.send(src1).await.unwrap();
    filtered_tx.send(parity0).await.unwrap();

    let got1 = decoder_recv.recv_from().await.unwrap();
    let got2 = decoder_recv.recv_from().await.unwrap();
    assert_eq!(got1, (Bytes::from_static(b"query-2-longer"), addr.clone()));
    assert_eq!(got2, (Bytes::from_static(b"query-1"), addr));

    assert_eq!(
        encoder_send.stats(),
        FecStats {
            source_sent: 2,
            parity_sent: 1,
            source_received: 1,
            source_recovered: 1,
        }
    );
    assert_eq!(decoder_recv.stats(), encoder_send.stats());
}

#[tokio::test(start_paused = true)]
async fn outbound_wrappers_fec_encode_recv_and_fec_decode_send_work_with_try_send_to() {
    let fec = FecConfig::reed_solomon(6, 4, Duration::from_millis(10)).unwrap();
    let (app_in_tx, app_in_rx) = mpsc::channel::<(Bytes, SocksAddr)>(32);
    let (app_out_tx, mut app_out_rx) = mpsc::channel::<(Bytes, SocksAddr)>(32);

    // Pair 2: FecEncodeRecv (reads raw) -> lossy QUIC datagrams -> FecDecodeSend (try_send_to)
    let mut encode_recv = FecEncodeRecv::new(Box::new(app_in_rx), fec.clone());
    let decode_send = FecDecodeSend::new(Arc::new(app_out_tx), fec);

    let addr: SocksAddr = "9.9.9.9:53".parse().unwrap();
    let payloads = [
        Bytes::from_static(b"pkt-0"),
        Bytes::from_static(b"pkt-1-mid"),
        Bytes::from_static(b"pkt-2-longest-payload"),
        Bytes::from_static(b"p3"),
    ];
    for p in &payloads {
        app_in_tx.send((p.clone(), addr.clone())).await.unwrap();
    }

    // Full block of 4 source + 2 parity = 6 FEC packets.
    let mut wire = Vec::new();
    for _ in 0..6 {
        wire.push(encode_recv.recv_from().await.unwrap());
    }

    // Drop 2 source packets (0 and 2), deliver remaining 4 via `try_send_to` (mimicking squic feed_datagram).
    for (idx, (pkt, dst)) in wire.into_iter().enumerate() {
        if idx != 0 && idx != 2 {
            decode_send.try_send_to(pkt, dst).await.unwrap();
        }
    }

    let mut received = Vec::new();
    for _ in 0..4 {
        let (p, dst) = app_out_rx.recv().await.unwrap();
        assert_eq!(dst, addr);
        received.push(p);
    }
    for expected in &payloads {
        assert!(received.contains(expected));
    }

    // Also test partial block flushed by timeout on FecEncodeRecv:
    app_in_tx
        .send((Bytes::from_static(b"tail-only"), addr.clone()))
        .await
        .unwrap();
    let tail_src = encode_recv.recv_from().await.unwrap();
    let _ = tail_src; // Lose tail_src!

    let (tail_parity, tail_addr) = {
        let flush_fut = encode_recv.recv_from();
        tokio::pin!(flush_fut);
        tokio::time::advance(Duration::from_millis(11)).await;
        flush_fut.await.unwrap()
    };
    decode_send
        .try_send_to(tail_parity, tail_addr)
        .await
        .unwrap();

    assert_eq!(
        app_out_rx.recv().await.unwrap(),
        (Bytes::from_static(b"tail-only"), addr)
    );

    assert_eq!(
        encode_recv.stats(),
        FecStats {
            source_sent: 5,      // 4 from full block + 1 tail source
            parity_sent: 3,      // 2 from full block + 1 tail parity
            source_received: 2,  // pkt-1 and pkt-3 received directly
            source_recovered: 3, // pkt-0, pkt-2, and tail-only recovered
        }
    );
    assert_eq!(decode_send.stats(), encode_recv.stats());
}

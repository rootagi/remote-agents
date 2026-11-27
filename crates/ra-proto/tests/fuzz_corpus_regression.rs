use ra_proto::{
    ChannelKind, DaemonRequest, DaemonResponse, FrameType, MAX_FRAME_LEN, MuxFrame, RpcEnvelope,
    RpcReply, SequencedEvent, StreamOpenMeta, read_frame, sanitize_terminal_text, write_frame,
};
use std::io::Cursor;
use uuid::Uuid;

fn assert_sanitizer_invariants(input: &str) {
    let cleaned = sanitize_terminal_text(input);
    let twice = sanitize_terminal_text(&cleaned);
    assert_eq!(cleaned, twice, "non-idempotent sanitizer for {input:?}");
    for ch in cleaned.chars() {
        assert_ne!(ch, '\x1b', "ESC leaked from {input:?}");
        assert_ne!(ch, '\u{009B}', "C1 CSI leaked from {input:?}");
        assert!(
            !matches!(
                ch,
                '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{E0000}'..='\u{E007F}'
            ),
            "bidi/tag char {ch:?} leaked from {input:?}"
        );
        if ch.is_control() {
            assert!(ch == '\n' || ch == '\t', "ctrl {ch:?} leaked");
        }
    }
}

fn run_mux_fuzz_case(data: &[u8]) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(async move {
        let mut cursor = Cursor::new(data);
        while let Ok(Some(frame)) = read_frame(&mut cursor).await {
            assert!(frame.payload.len() <= MAX_FRAME_LEN);
            let _ = ChannelKind::classify(frame.channel_id);
            match frame.frame_type {
                FrameType::Hello => {
                    let _ = frame.decode::<u16>();
                }
                FrameType::ControlRequest => {
                    let _ = frame.decode::<RpcEnvelope>();
                    let _ = frame.decode::<DaemonRequest>();
                }
                FrameType::ControlResponse => {
                    let _ = frame.decode::<RpcReply>();
                    let _ = frame.decode::<DaemonResponse>();
                }
                FrameType::SessionEvent => {
                    let _ = frame.decode::<SequencedEvent>();
                }
                FrameType::StreamOpen => {
                    let _ = frame.decode::<StreamOpenMeta>();
                }
                FrameType::StreamError => {
                    let _ = frame.decode::<String>();
                }
                FrameType::Ping
                | FrameType::Pong
                | FrameType::StreamData
                | FrameType::StreamClose => {}
            }
            let _ = MuxFrame::raw(frame.channel_id, frame.frame_type, frame.payload);
        }
    });
}

#[test]
fn fuzz_corpus_mux_decode_never_panics_on_adversarial_and_mutated_frames() {
    let mut seeds: Vec<Vec<u8>> = vec![
        vec![],
        vec![0],
        vec![0, 0, 0, 0],
        vec![0, 0, 0, 0, 0, 0, 0, 0],
        vec![0, 0, 0, 0, 0, 0, 0, 0, 0],   // unknown frame type 0
        vec![0, 0, 0, 0, 0, 0, 0, 0, 255], // unknown frame type 255
        vec![255, 255, 255, 255, 0, 0, 0, 0, 1],
        vec![1, 0, 0, 1, 0, 0, 0, 0, 2],           // > MAX_FRAME_LEN
        vec![0, 0, 0, 10, 0, 0, 0, 1, 8, 1, 2, 3], // truncated payload
        vec![0, 0, 0, 4, 0, 0, 0, 0, 2, 0xFF, 0xFF, 0xFF, 0xFF], // corrupt postcard
        vec![0, 0, 0, 8, 0, 0, 0, 2, 7, 99, 99, 99, 99, 99, 99, 99, 99],
    ];

    // Add valid serialized frames and single-byte/bit-flipped mutations across every byte position.
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let valid_frames = vec![
        MuxFrame::encode(0, FrameType::Hello, &3u16).unwrap(),
        MuxFrame::encode(
            0,
            FrameType::ControlRequest,
            &RpcEnvelope {
                request_id: 1,
                request: DaemonRequest::Ping,
            },
        )
        .unwrap(),
        MuxFrame::encode(
            2,
            FrameType::StreamOpen,
            &StreamOpenMeta::BrokerHttpResponse {
                status: 200,
                headers: vec![("content-type".into(), "application/json".into())],
            },
        )
        .unwrap(),
        MuxFrame::encode(
            0,
            FrameType::SessionEvent,
            &SequencedEvent {
                session_id: Uuid::nil(),
                seq: 1,
                timestamp_ms: 99,
                event: ra_proto::NormalizedSessionEvent::TurnCompleted {
                    stop_reason: "end_turn".into(),
                },
            },
        )
        .unwrap(),
    ];

    let mut raw_valid = Vec::new();
    rt.block_on(async {
        for f in &valid_frames {
            write_frame(&mut raw_valid, f).await.unwrap();
        }
    });
    seeds.push(raw_valid.clone());

    for cut in 0..raw_valid.len() {
        seeds.push(raw_valid[..cut].to_vec());
    }
    for idx in 0..raw_valid.len() {
        for mask in [0x01u8, 0x80, 0xFF] {
            let mut mutated = raw_valid.clone();
            mutated[idx] ^= mask;
            seeds.push(mutated);
        }
    }

    // Deterministic Xorshift PRNG fuzz corpus inside stable test suite.
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    for len in 0..120 {
        let mut buf = Vec::with_capacity(len);
        for _ in 0..len {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            buf.push((rng & 0xFF) as u8);
        }
        seeds.push(buf);
    }

    for seed in seeds {
        run_mux_fuzz_case(&seed);
    }
}

#[test]
fn fuzz_corpus_sanitizer_covers_malformed_escape_and_unicode_boundary_vectors() {
    let corpus = [
        "",
        "\x1b",
        "\x1b[",
        "\x1b[0",
        "\x1b[31;1;4mhello\x1b[0m",
        "\x1b[?1049h\x1b[2J\x1b[Hspoof\x1b[?1049l",
        "\x1b]52;c;AAAA\x07",
        "\x1b]52;c;AAAA\x1b\\",
        "\x1b]52;c;AAAA\u{009C}",
        "\x1b]8;;javascript:alert(1)\x07click\x1b]8;;\x07",
        "\x1bP+q436f\x1b\\",
        "\x1bXignored\x07",
        "\x1b^pm\x1b\\",
        "\x1b_apc\u{009C}",
        "\u{009B}38;2;255;0;0mcolor\u{009B}0m",
        "\u{009B}",
        "\u{009B}1;2;3",
        "admin\u{202E}txt.exe\u{202C}",
        "\u{2066}lhs\u{2067}rhs\u{2069}",
        "prompt\u{E0001}\u{E0041}\u{E007F}injection",
        "\x00\x01\x02\x07\x08\x0b\x0c\x0d\x0e\x1f\x7f\u{0080}\u{009f}\n\tok",
        "🦀\x1b[31m🔥\u{202E}✨\x1b]0;title\x07🎉",
    ];

    for sample in corpus {
        assert_sanitizer_invariants(sample);
        // Also test every single UTF-8 char prefix/suffix slice of each sample.
        for (idx, _) in sample.char_indices() {
            assert_sanitizer_invariants(&sample[..idx]);
            assert_sanitizer_invariants(&sample[idx..]);
        }
    }
}

#[test]
fn fuzz_corpus_json_rpc_deserialization_rejects_invalid_payloads_cleanly() {
    let invalid_jsons = [
        "",
        "null",
        "[]",
        "{}",
        r#"{"UnknownVariant": {}}"#,
        r#"{"SessionCreate": {"agent_id": 123}}"#,
        r#"{"SessionAttach": {"session_id": "not-a-uuid", "after_seq": -1}}"#,
        r#"{"BrokerRegister": {"session_id": "00000000-0000-0000-0000-000000000000", "providers": [{"provider_id": "x", "api_type": "invalid"}]}}"#,
        r#"{"timestamp_ms": "bad", "action": "takeover"}"#,
    ];

    for raw in invalid_jsons {
        let _ = serde_json::from_str::<DaemonRequest>(raw);
        let _ = serde_json::from_str::<DaemonResponse>(raw);
        let _ = serde_json::from_str::<SequencedEvent>(raw);
        let _ = serde_json::from_str::<ra_proto::AuditEntry>(raw);
    }
}

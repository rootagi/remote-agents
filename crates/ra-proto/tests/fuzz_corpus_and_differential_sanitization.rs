use proptest::prelude::*;
use ra_proto::{
    FrameType, MAX_FRAME_LEN, MUX_PROTOCOL_VERSION, MuxFrame, ProtoError, StreamOpenMeta,
    WireError, WireErrorCode, read_frame, sanitize_terminal_text, write_frame,
};
use std::collections::BTreeSet;
use uuid::Uuid;

#[test]
fn sanitize_differential_oracle_strips_all_ecma48_escape_grammars() {
    let ecma48_vectors = [
        // CSI (Control Sequence Introducer) with private prefixes, params, intermediates
        ("\x1b[?25lhidden\x1b[?25h", "hidden"),
        ("\x1b[38;2;255;0;128mrgb\x1b[0m", "rgb"),
        ("\x1b[2J\x1b[Hhome", "home"),
        // OSC (Operating System Command) terminated by BEL or ST
        ("\x1b]0;xterm title\x07after-bel", "after-bel"),
        (
            "\x1b]8;;https://evil.example\x1b\\click\x1b]8;;\x1b\\",
            "click",
        ),
        ("\x1b]52;c;dGVzdA==\x07safe", "safe"),
        // DCS / SOS / PM / APC strings terminated by ST
        ("\x1bPq#0;2;0;0;0\x1b\\img", "img"),
        ("\x1bXsecret-sos\x1b\\clean", "clean"),
        ("\x1b^privacy-msg\x1b\\ok", "ok"),
        ("\x1b_app-cmd\x1b\\done", "done"),
        // C0 controls other than \n and \t
        (
            "\x00\x01\x02\x07\x08\x0b\x0c\x0dabc\tdef\nghi",
            "abc\tdef\nghi",
        ),
        // C1 single-byte / UTF-8 encoded controls (U+0080..=U+009F)
        ("a\u{0085}b\u{009B}31mc\u{009D}0;x\u{009C}d", "abcd"),
        // BiDi isolates and overrides (Trojan Source class)
        (
            "if access\u{202E} /* \u{2066}user\u{2069} */",
            "if access /* user */",
        ),
        (
            "\u{202A}\u{202B}\u{202C}\u{202D}\u{202E}\u{2066}\u{2067}\u{2068}\u{2069}safe",
            "safe",
        ),
        // Truncated ESC at end of string
        ("prefix\x1b", "prefix"),
        ("prefix\x1b[12;34", "prefix"),
        ("prefix\x1b]52;c;unterminated", "prefix"),
        // Multilingual UTF-8 preservation alongside ANSI removal
        (
            "\x1b[32m日本語\x1b[0m 🚀 café naïve",
            "日本語 🚀 café naïve",
        ),
    ];

    for (raw, expected) in ecma48_vectors {
        let actual = sanitize_terminal_text(raw);
        assert_eq!(actual, expected, "raw={raw:?}");
        assert_eq!(sanitize_terminal_text(&actual), actual);
    }
}

#[tokio::test]
async fn mux_decoder_safely_rejects_corrupt_header_truncation_and_oversized_wire_frames() {
    // 1. Corrupt length prefix > MAX_FRAME_LEN + 1024 (`len` is bytes 0..4, `channel_id` 4..8, `type` 8)
    {
        let huge_len = (MAX_FRAME_LEN as u32) + 4096;
        let mut raw = Vec::new();
        raw.extend_from_slice(&huge_len.to_be_bytes());
        raw.extend_from_slice(&0u32.to_be_bytes());
        raw.push(FrameType::ControlRequest as u8);
        raw.extend_from_slice(&[0u8; 32]);

        let mut cursor = std::io::Cursor::new(raw);
        let res = read_frame(&mut cursor).await;
        assert!(matches!(res, Err(ProtoError::FrameTooLarge { .. })));
    }

    // 2. Unknown FrameType byte
    {
        let mut raw = Vec::new();
        raw.extend_from_slice(&4u32.to_be_bytes());
        raw.extend_from_slice(&0u32.to_be_bytes());
        raw.push(0xFE);
        raw.extend_from_slice(&[1, 2, 3, 4]);
        let mut cursor = std::io::Cursor::new(raw);
        let res = read_frame(&mut cursor).await;
        assert!(matches!(res, Err(ProtoError::UnknownFrameType(0xFE))));
    }

    // 3. Truncated mid-header returns UnexpectedEof / Io error, never panics
    for prefix_len in 1..9 {
        let frame = MuxFrame::encode(0, FrameType::Hello, &MUX_PROTOCOL_VERSION).unwrap();
        let mut wire = Vec::new();
        write_frame(&mut wire, &frame).await.unwrap();
        let mut cursor = std::io::Cursor::new(&wire[..prefix_len]);
        let res = read_frame(&mut cursor).await;
        assert!(res.is_err(), "expected EOF error at len {prefix_len}");
    }

    // 4. Empty stream returns Ok(None) cleanly
    {
        let mut cursor = std::io::Cursor::new(Vec::<u8>::new());
        assert!(read_frame(&mut cursor).await.unwrap().is_none());
    }
}

#[test]
fn wire_error_exit_code_partition_and_display_formatting() {
    let mut exit_codes = BTreeSet::new();
    let all = [
        WireErrorCode::InvalidRequest,
        WireErrorCode::NotFound,
        WireErrorCode::Unauthorized,
        WireErrorCode::WorkspaceMissing,
        WireErrorCode::WorkspaceBoundaryViolation,
        WireErrorCode::AgentUnavailable,
        WireErrorCode::AgentExited,
        WireErrorCode::AuthRequired,
        WireErrorCode::ProtocolMismatch,
        WireErrorCode::Conflict,
        WireErrorCode::Internal,
    ];
    for code in all {
        let ec = code.exit_code();
        assert!((1..=15).contains(&ec));
        exit_codes.insert(ec);
        let we = WireError::new(code, "detail message");
        let rendered = we.to_string();
        assert!(rendered.contains("detail message"));
    }
    assert_eq!(exit_codes, BTreeSet::from([1, 2, 10, 12, 13, 14, 15]));
}

#[test]
fn stream_open_meta_all_variants_roundtrip_strictly() {
    let sid = Uuid::new_v4();
    let aid = Uuid::new_v4();
    let metas = vec![
        StreamOpenMeta::BrokerHttpRequest {
            session_id: sid,
            target_provider: "anthropic".into(),
            method: "POST".into(),
            path_and_query: "/v1/messages?beta=true".into(),
            headers: vec![
                ("anthropic-version".into(), "2023-06-01".into()),
                ("content-type".into(), "application/json".into()),
            ],
        },
        StreamOpenMeta::BrokerHttpResponse {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
        },
        StreamOpenMeta::AttachmentUpload {
            session_id: sid,
            attachment_id: aid,
            filename: "screenshot.png".into(),
            mime_type: "image/png".into(),
            size_bytes: 123_456,
        },
    ];

    for (idx, m) in metas.into_iter().enumerate() {
        let ch = if idx == 2 { 1 } else { 2 };
        let frame = MuxFrame::encode(ch, FrameType::StreamOpen, &m).unwrap();
        let decoded: StreamOpenMeta = frame.decode().unwrap();
        assert_eq!(decoded, m);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(160))]

    #[test]
    fn prop_arbitrary_byte_stream_never_panics_mux_read_frame(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(async move {
            let mut cursor = std::io::Cursor::new(bytes);
            while let Ok(Some(_)) = read_frame(&mut cursor).await {}
        });
    }

    #[test]
    fn prop_arbitrary_ansi_escaped_strings_preserve_inner_printable_ascii(
        prefix in "[a-zA-Z0-9 ]{0,20}",
        middle in "[a-zA-Z0-9 ]{0,20}",
        suffix in "[a-zA-Z0-9 ]{0,20}",
        color_code in 30u8..=47,
    ) {
        let injected = format!("{prefix}\x1b[{color_code};1m{middle}\x1b[0m\x1b]0;bad\x07{suffix}");
        let clean = sanitize_terminal_text(&injected);
        let expected = format!("{prefix}{middle}{suffix}");
        prop_assert_eq!(clean, expected);
    }
}

use proptest::prelude::*;
use ra_proto::{
    ChannelKind, FrameType, MAX_FRAME_LEN, MuxFrame, NormalizedSessionEvent, ProtoError,
    SequencedEvent, SessionStatus, StreamOpenMeta, read_frame, sanitize_terminal_text, write_frame,
};
use uuid::Uuid;

#[test]
fn proto_error_variants_format_informative_diagnostics() {
    let f_err = ProtoError::FrameTooLarge {
        size: MAX_FRAME_LEN + 100,
        max: MAX_FRAME_LEN,
    };
    assert!(f_err.to_string().contains("frame too large"));

    let t_err = ProtoError::UnknownFrameType(77);
    assert!(t_err.to_string().contains("0x4d"));

    let io_err = ProtoError::Io(std::io::Error::new(
        std::io::ErrorKind::UnexpectedEof,
        "truncated",
    ));
    assert!(io_err.to_string().contains("truncated"));
}

#[tokio::test]
async fn interleaved_control_data_and_broker_channels_survive_single_mux_wire_intact() {
    let sid = Uuid::new_v4();
    let aid = Uuid::new_v4();

    let sequence = vec![
        MuxFrame::encode(0, FrameType::Ping, &1_u64).unwrap(),
        MuxFrame::encode(
            1,
            FrameType::StreamOpen,
            &StreamOpenMeta::AttachmentUpload {
                session_id: sid,
                attachment_id: aid,
                filename: "trace.log".into(),
                mime_type: "text/plain".into(),
                size_bytes: 5,
            },
        )
        .unwrap(),
        MuxFrame::encode(
            2,
            FrameType::StreamOpen,
            &StreamOpenMeta::BrokerHttpRequest {
                session_id: sid,
                target_provider: "openai".into(),
                method: "POST".into(),
                path_and_query: "/v1/responses".into(),
                headers: vec![],
            },
        )
        .unwrap(),
        MuxFrame::raw(1, FrameType::StreamData, b"abcde".to_vec()).unwrap(),
        MuxFrame::raw(2, FrameType::StreamData, b"{}".to_vec()).unwrap(),
        MuxFrame::encode(
            0,
            FrameType::SessionEvent,
            &SequencedEvent {
                session_id: sid,
                seq: 1,
                timestamp_ms: 99,
                event: NormalizedSessionEvent::StateChanged {
                    status: SessionStatus::Running,
                    detail: None,
                },
            },
        )
        .unwrap(),
        MuxFrame::raw(1, FrameType::StreamClose, vec![]).unwrap(),
        MuxFrame::raw(2, FrameType::StreamClose, vec![]).unwrap(),
    ];

    let mut wire = Vec::new();
    for f in &sequence {
        write_frame(&mut wire, f).await.unwrap();
    }

    let mut cursor = std::io::Cursor::new(wire);
    let mut decoded = Vec::new();
    while let Some(frame) = read_frame(&mut cursor).await.unwrap() {
        match frame.channel_id {
            0 => assert_eq!(
                ChannelKind::classify(frame.channel_id),
                ChannelKind::Control
            ),
            c if c % 2 == 1 => assert_eq!(ChannelKind::classify(c), ChannelKind::ClientData),
            c => assert_eq!(ChannelKind::classify(c), ChannelKind::DaemonBroker),
        }
        decoded.push(frame);
    }
    assert_eq!(decoded, sequence);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn prop_multibyte_unicode_without_controls_survives_sanitization_byte_for_byte(
        text in "([a-zA-Z0-9 .,!?\\t\\n]|café|日本語|🚀|αβγ){0,32}",
    ) {
        let cleaned = sanitize_terminal_text(&text);
        prop_assert_eq!(cleaned, text);
    }

    #[test]
    fn prop_raw_mux_frames_preserve_exact_channel_type_and_payload_across_codec(
        channel_id in any::<u32>(),
        payload in proptest::collection::vec(any::<u8>(), 0..512),
    ) {
        let frame = MuxFrame::raw(channel_id, FrameType::StreamData, payload.clone()).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let decoded = rt.block_on(async move {
            let mut buf = Vec::new();
            write_frame(&mut buf, &frame).await.unwrap();
            let mut cursor = std::io::Cursor::new(buf);
            read_frame(&mut cursor).await.unwrap().unwrap()
        });
        prop_assert_eq!(decoded.channel_id, channel_id);
        prop_assert_eq!(decoded.frame_type, FrameType::StreamData);
        prop_assert_eq!(decoded.payload, payload);
    }
}

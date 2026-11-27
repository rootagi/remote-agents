#![no_main]

use libfuzzer_sys::fuzz_target;
use ra_proto::{
    ChannelKind, DaemonRequest, DaemonResponse, FrameType, MAX_FRAME_LEN, MuxFrame, RpcEnvelope,
    RpcReply, SequencedEvent, StreamOpenMeta, read_frame,
};
use std::io::Cursor;

fuzz_target!(|data: &[u8]| {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio current_thread rt");
    rt.block_on(async {
        let mut cursor = Cursor::new(data);
        while let Ok(Some(frame)) = read_frame(&mut cursor).await {
            assert!(frame.payload.len() <= MAX_FRAME_LEN);
            let _ = ChannelKind::classify(frame.channel_id);
            match frame.frame_type {
                FrameType::Hello => {
                    let _ = frame.decode::<u16>();
                }
                FrameType::ControlRequest => {
                    if let Ok(env) = frame.decode::<RpcEnvelope>() {
                        let _ = serde_json::to_vec(&env.request);
                    }
                    let _ = frame.decode::<DaemonRequest>();
                }
                FrameType::ControlResponse => {
                    if let Ok(reply) = frame.decode::<RpcReply>() {
                        let _ = serde_json::to_vec(&reply.response);
                    }
                    let _ = frame.decode::<DaemonResponse>();
                }
                FrameType::SessionEvent => {
                    if let Ok(ev) = frame.decode::<SequencedEvent>() {
                        let _ = serde_json::to_string(&ev);
                    }
                }
                FrameType::StreamOpen => {
                    let _ = frame.decode::<StreamOpenMeta>();
                }
                FrameType::StreamError => {
                    let _ = frame.decode::<String>();
                }
                FrameType::Ping | FrameType::Pong | FrameType::StreamData | FrameType::StreamClose => {}
            }
            let _ = MuxFrame::raw(frame.channel_id, frame.frame_type, frame.payload);
        }
    });
});

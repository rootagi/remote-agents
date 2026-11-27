use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use ra_proto::{
    DaemonRequest, FrameType, MuxFrame, NormalizedSessionEvent, PermissionMode, RpcEnvelope,
    SequencedEvent, read_frame, sanitize_terminal_text, write_frame,
};
use std::hint::black_box;
use tokio::io::duplex;
use uuid::Uuid;

fn bench_mux_encode_decode(c: &mut Criterion) {
    let mut group = c.benchmark_group("ra_proto_mux");
    let sample_event = SequencedEvent {
        session_id: Uuid::nil(),
        seq: 42,
        timestamp_ms: 1_700_000_000_000,
        event: NormalizedSessionEvent::MessageChunk {
            text: "Streaming code diff output for token bucket rate limiter\n".repeat(4),
        },
    };
    let sample_req = RpcEnvelope {
        request_id: 99,
        request: DaemonRequest::SessionSendPrompt {
            session_id: Uuid::nil(),
            text: "Refactor the mux decoder and verify edge cases".into(),
        },
    };

    group.bench_function("encode_sequenced_event", |b| {
        b.iter(|| MuxFrame::encode(0, FrameType::SessionEvent, black_box(&sample_event)).unwrap())
    });

    let encoded_event = MuxFrame::encode(0, FrameType::SessionEvent, &sample_event).unwrap();
    group.bench_function("decode_sequenced_event", |b| {
        b.iter(|| {
            black_box(&encoded_event)
                .decode::<SequencedEvent>()
                .unwrap()
        })
    });

    group.bench_function("encode_rpc_envelope", |b| {
        b.iter(|| MuxFrame::encode(0, FrameType::ControlRequest, black_box(&sample_req)).unwrap())
    });

    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    for size in [64usize, 4096, 65536] {
        let payload = vec![b'x'; size];
        group.throughput(Throughput::Bytes(size as u64));
        group.bench_with_input(
            BenchmarkId::new("duplex_round_trip", size),
            &payload,
            |b, data| {
                b.iter_batched(
                    || {
                        let frame = MuxFrame::raw(1, FrameType::StreamData, data.clone()).unwrap();
                        let (tx, rx) = duplex(size + 1024);
                        (frame, tx, rx)
                    },
                    |(frame, mut tx, mut rx)| {
                        rt.block_on(async move {
                            write_frame(&mut tx, &frame).await.unwrap();
                            drop(tx);
                            let decoded = read_frame(&mut rx).await.unwrap().unwrap();
                            black_box(decoded.payload.len());
                        });
                    },
                    BatchSize::SmallInput,
                )
            },
        );
    }
    group.finish();
}

fn bench_sanitizer(c: &mut Criterion) {
    let mut group = c.benchmark_group("ra_proto_sanitize");
    let clean_text = "fn main() { println!(\"hello world\"); }\n".repeat(32);
    let dirty_text =
        "\x1b[31mError:\x1b[0m \x1b]52;c;ZXZpbA==\x07\u{202E}bad.exe \x1bPtmux;\x1b\\ok\n"
            .repeat(32);

    group.throughput(Throughput::Bytes(clean_text.len() as u64));
    group.bench_function("clean_ascii", |b| {
        b.iter(|| sanitize_terminal_text(black_box(&clean_text)))
    });

    group.throughput(Throughput::Bytes(dirty_text.len() as u64));
    group.bench_function("hostile_escapes_and_bidi", |b| {
        b.iter(|| sanitize_terminal_text(black_box(&dirty_text)))
    });
    group.finish();

    let _ = PermissionMode::Ask;
}

criterion_group!(benches, bench_mux_encode_decode, bench_sanitizer);
criterion_main!(benches);

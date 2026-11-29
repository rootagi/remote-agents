//! Phase 4: Property-based tests fuzzing Markdown streaming, ANSI escape parsing,
//! wide Unicode/CJK/emoji/RTL characters, and terminal rendering across random widths.

use proptest::prelude::*;
use ra_proto::NormalizedSessionEvent;
use ra_tui::ansi_escape::ansi_escape_line;
use ra_tui::bridge::session_widget::RemoteSessionWidget;
use ra_tui::fuzzy_match::fuzzy_match;
use ra_tui::remote_header::RemoteTelemetry;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use uuid::Uuid;

fn markdown_chunk_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            Just("# Heading\n".to_string()),
            Just("```rust\nlet x = 42;\n```\n".to_string()),
            Just("| A | B |\n|---|---|\n| 1 | 2 |\n".to_string()),
            Just("日本語テスト 🚀🔥 café\n".to_string()),
            Just("مرحبا بالعالم `code` https://example.com/a/b/c\n".to_string()),
            Just("\x1b[31mred\x1b[0m plain\twith\ttabs\n".to_string()),
            ".{0,60}",
        ],
        1..6,
    )
    .prop_map(|parts| parts.join(""))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn streaming_markdown_and_render_never_panic_for_any_width(
        chunks in prop::collection::vec(markdown_chunk_strategy(), 1..5),
        width in 24u16..=180u16,
        height in 8u16..=40u16,
    ) {
        let telemetry = RemoteTelemetry::new(
            Uuid::nil(),
            "codex".into(),
            "host".into(),
            "/tmp/ws".into(),
        );
        let mut widget = RemoteSessionWidget::new(telemetry, ra_tui::test_frame_requester(), false);
        widget.set_viewport_width(width);

        for (i, chunk) in chunks.into_iter().enumerate() {
            let _ = widget.apply_session_event(
                (i + 1) as u64,
                NormalizedSessionEvent::MessageChunk { text: chunk },
            );
            let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
            let _ = widget.render_into(Rect::new(0, 0, width, height), &mut buf);
        }

        let _ = widget.apply_session_event(
            999,
            NormalizedSessionEvent::TurnCompleted {
                stop_reason: "end_turn".into(),
            },
        );
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        let _ = widget.render_into(Rect::new(0, 0, width, height), &mut buf);
    }

    #[test]
    fn ansi_escape_and_fuzzy_match_handle_arbitrary_unicode(
        text in ".*",
        query in "[a-zA-Z0-9_./-]{0,12}",
    ) {
        let _ = ansi_escape_line(&text);
        if let Some((indices, _score)) = fuzzy_match(&text, &query) {
            let char_len = text.chars().count();
            for idx in indices {
                prop_assert!(idx < char_len);
            }
        }
    }
}

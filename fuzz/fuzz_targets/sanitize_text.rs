#![no_main]

use libfuzzer_sys::fuzz_target;
use ra_proto::sanitize_terminal_text;

fuzz_target!(|data: &[u8]| {
    if let Ok(input) = std::str::from_utf8(data) {
        let cleaned = sanitize_terminal_text(input);
        let twice = sanitize_terminal_text(&cleaned);
        assert_eq!(cleaned, twice, "sanitizer must be idempotent");
        for ch in cleaned.chars() {
            assert_ne!(ch, '\x1b', "ESC must never survive sanitization");
            assert_ne!(ch, '\u{009B}', "C1 CSI must never survive sanitization");
            assert!(
                !matches!(
                    ch,
                    '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{E0000}'..='\u{E007F}'
                ),
                "bidi/tag control character leaked: {ch:?}"
            );
            if ch.is_control() {
                assert!(ch == '\n' || ch == '\t', "unexpected control char: {ch:?}");
            }
        }
    }
});

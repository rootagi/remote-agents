use ra_proto::sanitize_terminal_text;

fn assert_no_unsafe_controls(cleaned: &str) {
    for ch in cleaned.chars() {
        assert_ne!(ch, '\x1b', "raw ESC leaked in: {cleaned:?}");
        assert_ne!(ch, '\u{009B}', "C1 CSI leaked in: {cleaned:?}");
        assert!(
            !matches!(
                ch,
                '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{E0000}'..='\u{E007F}'
            ),
            "bidi or tag control char {ch:?} leaked in: {cleaned:?}"
        );
        if ch.is_control() {
            assert!(
                ch == '\n' || ch == '\t',
                "unexpected control char {ch:?} leaked in: {cleaned:?}"
            );
        }
    }
}

#[test]
fn preserves_plain_utf8_markdown_emojis_and_whitespace() {
    let inputs = [
        "",
        "hello world",
        "line 1\n\tindented line 2\n",
        "fn add(a: i32, b: i32) -> i32 { a + b }",
        "Café résumé naïve — Tokyo 東京 🚀🦀✨",
        "| col1 | col2 |\n|---|---|\n| α | β |\n",
    ];
    for input in inputs {
        let out = sanitize_terminal_text(input);
        assert_eq!(out, input);
        assert_no_unsafe_controls(&out);
    }
}

#[test]
fn strips_all_csi_sgr_cursor_and_erase_sequences() {
    let cases = [
        ("\x1b[31mred\x1b[0m", "red"),
        ("\x1b[1;38;5;208morange\x1b[39;22m", "orange"),
        ("\x1b[2J\x1b[Hclear", "clear"),
        ("\x1b[?25lhidden\x1b[?25h", "hidden"),
        ("\x1b[10;20fmoved", "moved"),
        ("\x1b[0Kleftover", "leftover"),
        ("prefix\x1b[9999D\x1b[2Kspoof", "prefixspoof"),
        ("bracket\x1b[12;34", "bracket"), // truncated CSI without final byte
    ];
    for (evil, expected) in cases {
        let cleaned = sanitize_terminal_text(evil);
        assert_eq!(cleaned, expected, "input={evil:?}");
        assert_no_unsafe_controls(&cleaned);
    }
}

#[test]
fn strips_osc52_clipboard_hijacks_hyperlinks_and_window_titles() {
    let cases = [
        ("\x1b]52;c;c2VjcmV0\x07ok", "ok"),
        ("\x1b]52;p;ZXZpbA==\x1b\\done", "done"),
        ("\x1b]52;c;abc\u{009C}tail", "tail"),
        ("\x1b]0;rm -rf /\x07safe", "safe"),
        ("\x1b]2;Fake Prompt\x1b\\real", "real"),
        (
            "Click \x1b]8;;https://evil.invalid\x07here\x1b]8;;\x07 now",
            "Click here now",
        ),
        ("unterminated\x1b]52;c;never_closed", "unterminated"),
    ];
    for (evil, expected) in cases {
        let cleaned = sanitize_terminal_text(evil);
        assert_eq!(cleaned, expected, "input={evil:?}");
        assert_no_unsafe_controls(&cleaned);
    }
}

#[test]
fn strips_dcs_sos_pm_apc_and_c1_csi_sequences() {
    let cases = [
        ("a\x1bPtmux;\x1b\\b", "ab"), // inner ESC \ terminates DCS right before 'b'
        ("a\x1bPq#0;2;0;0;0\x1b\\b", "ab"),
        ("a\x1bXignored\x1b\\b", "ab"),
        ("a\x1b^privacy\x1b\\b", "ab"),
        ("a\x1b_apc payload\x07b", "ab"),
        ("a\x1b_apc st\u{009C}b", "ab"),
        ("x\u{009B}31mred\u{009B}0my", "xredy"),
        ("x\u{009B}2Jy", "xy"),
    ];
    for (evil, expected) in cases {
        let cleaned = sanitize_terminal_text(evil);
        assert_eq!(cleaned, expected, "input={evil:?}");
        assert_no_unsafe_controls(&cleaned);
    }
}

#[test]
fn strips_single_char_esc_commands_and_trailing_esc() {
    let cases = [
        ("\x1b7saved\x1b8", "saved"),
        ("\x1bcreset", "reset"),
        ("\x1bMreverse", "reverse"),
        ("trailing\x1b", "trailing"),
        ("\x1b", ""),
    ];
    for (evil, expected) in cases {
        let cleaned = sanitize_terminal_text(evil);
        assert_eq!(cleaned, expected, "input={evil:?}");
        assert_no_unsafe_controls(&cleaned);
    }
}

#[test]
fn strips_trojan_source_bidi_overrides_and_unicode_tag_blocks() {
    let bidi_chars = [
        '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}', '\u{202E}', '\u{2066}', '\u{2067}',
        '\u{2068}', '\u{2069}',
    ];
    for ch in bidi_chars {
        let input = format!("if {ch}isAdmin{ch} == false");
        let cleaned = sanitize_terminal_text(&input);
        assert_eq!(cleaned, "if isAdmin == false");
        assert_no_unsafe_controls(&cleaned);
    }

    // Unicode Tag characters U+E0000..=U+E007F (used for invisible prompt injection)
    let mut tag_evil = String::from("visible");
    for code in 0xE0000u32..=0xE007Fu32 {
        if let Some(ch) = char::from_u32(code) {
            tag_evil.push(ch);
        }
    }
    tag_evil.push_str("_text");
    let cleaned = sanitize_terminal_text(&tag_evil);
    assert_eq!(cleaned, "visible_text");
    assert_no_unsafe_controls(&cleaned);
}

fn is_c1_sequence_introducer(code: u32) -> bool {
    matches!(code, 0x1B | 0x90 | 0x98 | 0x9B | 0x9D | 0x9E | 0x9F)
}

#[test]
fn strips_c0_and_c1_control_bytes_except_newline_and_tab() {
    // Test concatenated C0/C1 control characters (excluding ESC 0x1B and C1 sequence starters
    // 0x90/0x98/0x9B/0x9D/0x9E/0x9F which consume string payloads until ST/final byte).
    let mut evil = String::new();
    for code in 0u32..=0x9Fu32 {
        if is_c1_sequence_introducer(code) {
            continue;
        }
        if let Some(ch) = char::from_u32(code)
            && ch.is_control()
        {
            evil.push(ch);
        }
    }
    evil.push_str("clean");
    let cleaned = sanitize_terminal_text(&evil);
    assert_eq!(cleaned, "\t\nclean");
    assert_no_unsafe_controls(&cleaned);

    // Also verify every individual C0/C1 non-introducer control between delimiters.
    for code in 0u32..=0x9Fu32 {
        if is_c1_sequence_introducer(code) {
            continue;
        }
        if let Some(ch) = char::from_u32(code)
            && ch.is_control()
        {
            let s = format!("A{ch}B");
            let out = sanitize_terminal_text(&s);
            if ch == '\n' || ch == '\t' {
                assert_eq!(out, s);
            } else {
                assert_eq!(out, "AB", "control U+{code:04X} not stripped");
            }
        }
    }
}

#[test]
fn handles_carriage_returns_bel_backspace_and_nul_safely() {
    let input = "line1\r\nline2\x08\x08\x07\x00end";
    let cleaned = sanitize_terminal_text(input);
    assert_eq!(cleaned, "line1\nline2end");
    assert_no_unsafe_controls(&cleaned);
}

#[test]
fn sanitizer_is_idempotent_across_combined_hostile_vectors() {
    let payload = concat!(
        "\x1b]52;c;SGVsbG8=\x07",
        "\x1b[38;2;255;0;0mCRITICAL:\x1b[0m ",
        "\u{202E}txt.sh\u{202C}",
        "\u{E0020}\u{E0041}",
        "\x1bP1$r0m\x1b\\",
        "\u{009B}1;32mPASS\u{009B}0m\n\tok"
    );
    let once = sanitize_terminal_text(payload);
    let twice = sanitize_terminal_text(&once);
    assert_eq!(once, twice);
    assert_eq!(once, "CRITICAL: txt.shPASS\n\tok");
    assert_no_unsafe_controls(&once);
}

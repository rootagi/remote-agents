/// Sanitize untrusted terminal text emitted by remote AI agents.
///
/// Strips ANSI/VT escape sequences (CSI, OSC, DCS/APC/PM/SOS, C1 CSI, single-char ESC commands)
/// and dangerous Unicode directional/tag control characters to prevent terminal injection,
/// clipboard hijacking (OSC 52), or Trojan Source visual spoofing while preserving
/// printable text, newlines, and tabs.
#[must_use]
pub fn sanitize_terminal_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                // CSI: ESC [ ... final_byte (@..=~)
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] ... (BEL | ESC \ | C1 ST)
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' || c == '\u{009C}' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // DCS / SOS / PM / APC strings terminated by ST (ESC \ or C1 ST) or BEL
                Some('P' | 'X' | '^' | '_') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' || c == '\u{009C}' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }

        // C1 CSI (U+009B): consume parameter/intermediate bytes through final byte (@..=~)
        if ch == '\u{009B}' {
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
            continue;
        }

        // C1 OSC/DCS/SOS/PM/APC (8-bit control strings): consume until BEL, C1 ST (U+009C), or ESC \
        if matches!(
            ch,
            '\u{0090}' | '\u{0098}' | '\u{009D}' | '\u{009E}' | '\u{009F}'
        ) {
            while let Some(c) = chars.next() {
                if c == '\x07' || c == '\u{009C}' {
                    break;
                }
                if c == '\x1b' && chars.peek() == Some(&'\\') {
                    chars.next();
                    break;
                }
            }
            continue;
        }

        // Strip C0/C1 control characters except \n and \t, plus bidi overrides & tag block.
        let is_bidi_or_tag = matches!(
            ch,
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{E0000}'..='\u{E007F}'
        );
        let is_unsafe_ctrl = ch.is_control() && ch != '\n' && ch != '\t';
        if !is_unsafe_ctrl && !is_bidi_or_tag {
            out.push(ch);
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_osc52_and_csi_and_bidi_controls() {
        let evil = "Hello \x1b]52;c;ZXZpbA==\x07world\x1b[31m!\x1b[0m \u{202E}txt.exe\n\t";
        assert_eq!(sanitize_terminal_text(evil), "Hello world! txt.exe\n\t");
    }

    #[test]
    fn strips_c1_csi_and_dcs_sequences() {
        let evil = "safe\u{009B}2J\x1bPtmux;evil\x1b\\text";
        assert_eq!(sanitize_terminal_text(evil), "safetext");
    }
}

use std::borrow::Cow;

/// Display only. Borrow unchanged text so callers can distinguish real
/// Bidi_Control characters from literal marker text such as "[RLO]".
pub(super) fn visible_bidi(text: &str) -> Cow<'_, str> {
    let mut output = String::new();
    let mut start = 0;
    for (at, ch) in text.char_indices() {
        let marker = match ch {
            '\u{061C}' => "[ALM]",
            '\u{200E}' => "[LRM]",
            '\u{200F}' => "[RLM]",
            '\u{202A}' => "[LRE]",
            '\u{202B}' => "[RLE]",
            '\u{202C}' => "[PDF]",
            '\u{202D}' => "[LRO]",
            '\u{202E}' => "[RLO]",
            '\u{2066}' => "[LRI]",
            '\u{2067}' => "[RLI]",
            '\u{2068}' => "[FSI]",
            '\u{2069}' => "[PDI]",
            _ => continue,
        };
        output.push_str(&text[start..at]);
        output.push_str(marker);
        start = at + ch.len_utf8();
    }
    if start == 0 {
        return Cow::Borrowed(text);
    }
    output.push_str(&text[start..]);
    Cow::Owned(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reveals_all_bidi_controls_in_logical_order() {
        let text = "\u{061C}가\u{200E}\u{200F}\u{202A}\u{202B}\u{202C}\u{202D}\u{202E}\
                    😀\u{2066}\u{2067}\u{2068}\u{2069}";
        let shown = visible_bidi(text);
        assert_eq!(
            shown,
            "[ALM]가[LRM][RLM][LRE][RLE][PDF][LRO][RLO]😀[LRI][RLI][FSI][PDI]"
        );
        assert!(matches!(visible_bidi(&shown), Cow::Borrowed(_)));
    }

    #[test]
    fn leaves_ordinary_rtl_text_joiners_and_literal_markers_alone() {
        for name in [
            "",
            "photo[RLO]gnp.exe",
            "עברית العربية 한글 👩\u{200D}💻.txt",
        ] {
            assert!(matches!(visible_bidi(name), Cow::Borrowed(value) if value == name));
        }
    }
}

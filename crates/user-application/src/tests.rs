use super::*;
#[test]
fn display_names_are_trimmed_and_bound_in_unicode_characters() {
    assert_eq!(
        DisplayName::new("\u{3000}将棋\u{00a0}".into())
            .unwrap()
            .as_str(),
        "将棋"
    );
    assert!(DisplayName::new("界".repeat(80)).is_ok());
    assert!(DisplayName::new("駒👩‍🎨".into()).is_ok());
    for name in [
        "".into(),
        "  ".into(),
        "界".repeat(81),
        "a\nb".into(),
        "a\0b".into(),
        "\u{3000}\u{00a0}".into(),
        "\u{0301}\u{200d}\u{fe0f}".into(),
        "\u{115f}\u{3164}".into(),
        "\u{e000}".into(),
        "\u{2800}".into(),
    ] {
        assert_eq!(DisplayName::new(name), Err(Error::InvalidInput));
    }
}

#[test]
fn display_names_reject_controls_and_disallowed_formatting_before_trimming() {
    for c in [
        '\t', '\r', '\n', '\u{0085}', '\u{2028}', '\u{2029}', '\u{061c}', '\u{200b}', '\u{200e}',
        '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2060}',
        '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}', '\u{feff}',
    ] {
        assert_eq!(
            DisplayName::new(format!("{c}棋士{c}")),
            Err(Error::InvalidInput)
        );
    }
}

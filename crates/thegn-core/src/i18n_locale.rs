//! Pure startup locale precedence.

use std::borrow::Cow;

use unic_langid::LanguageIdentifier;

pub(crate) const DEFAULT_LOCALE: &str = "en-US";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocaleSource {
    Freeze,
    Config,
    LcAll,
    LcMessages,
    Lang,
    Default,
    Pseudolocale,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocaleResolution {
    pub language: LanguageIdentifier,
    pub source: LocaleSource,
    pub diagnostic: Option<String>,
    pub pseudolocale: bool,
}

/// Resolve the startup locale without reading process state.
///
/// With `auto` config, the POSIX precedence for message text applies:
/// `LC_ALL`, then `LC_MESSAGES`, then `LANG`.
pub fn resolve_locale(
    config_language: Option<&str>,
    lc_all: Option<&str>,
    lc_messages: Option<&str>,
    lang: Option<&str>,
    freeze: bool,
    pseudolocale_requested: bool,
) -> LocaleResolution {
    if freeze {
        return resolved_default(LocaleSource::Freeze, None);
    }
    if pseudolocale_requested {
        return LocaleResolution {
            language: default_language(),
            source: LocaleSource::Pseudolocale,
            diagnostic: None,
            pseudolocale: true,
        };
    }

    let config = config_language.unwrap_or_default().trim();
    if config != "auto" {
        return parse_or_default(config, LocaleSource::Config);
    }
    if let Some(value) = non_empty(lc_all) {
        return parse_or_default(value, LocaleSource::LcAll);
    }
    if let Some(value) = non_empty(lc_messages) {
        return parse_or_default(value, LocaleSource::LcMessages);
    }
    if let Some(value) = non_empty(lang) {
        return parse_or_default(value, LocaleSource::Lang);
    }
    resolved_default(LocaleSource::Default, None)
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn parse_or_default(value: &str, source: LocaleSource) -> LocaleResolution {
    // Config is documented as BCP-47, while LC_ALL/LC_MESSAGES/LANG carry
    // POSIX spellings such as `ja_JP.UTF-8`. The removed `sys-locale` adapter
    // performed this conversion; keep it at the pure resolver boundary.
    let parse_value = match source {
        LocaleSource::LcAll | LocaleSource::LcMessages | LocaleSource::Lang => {
            normalize_posix_locale(value)
        }
        _ => Cow::Borrowed(value),
    };
    // `C` and `POSIX` (with or without a codeset, e.g. the ubiquitous
    // `C.UTF-8`) are the portable default locale, not malformed input: they
    // select the built-in default without a diagnostic.
    if matches!(
        source,
        LocaleSource::LcAll | LocaleSource::LcMessages | LocaleSource::Lang
    ) && matches!(parse_value.as_ref(), "C" | "POSIX")
    {
        return resolved_default(source, None);
    }
    match parse_value.parse::<LanguageIdentifier>() {
        Ok(language) => LocaleResolution {
            language,
            source,
            diagnostic: None,
            pseudolocale: false,
        },
        Err(_) => resolved_default(
            LocaleSource::Default,
            Some(format!(
                "i18n: invalid language '{value}', falling back to {DEFAULT_LOCALE}"
            )),
        ),
    }
}

fn normalize_posix_locale(value: &str) -> Cow<'_, str> {
    let base = value
        .split_once(['.', '@'])
        .map_or(value, |(base, _suffix)| base);
    if base.contains('_') || base.len() != value.len() {
        Cow::Owned(base.replace('_', "-"))
    } else {
        Cow::Borrowed(value)
    }
}

/// Remove bidi formatting controls from text composed into host chrome.
///
/// Ordinary RTL letters are preserved. The removed characters have no
/// display width, and returning borrowed text keeps clean per-frame strings
/// allocation-free.
pub fn neutralize_bidi_controls(text: &str) -> Cow<'_, str> {
    const BIDI_CONTROLS: &[char] = &[
        '\u{061c}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
        '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
    ];

    if !text.chars().any(|ch| BIDI_CONTROLS.contains(&ch)) {
        return Cow::Borrowed(text);
    }

    Cow::Owned(
        text.chars()
            .filter(|ch| !BIDI_CONTROLS.contains(ch))
            .collect(),
    )
}

fn resolved_default(source: LocaleSource, diagnostic: Option<String>) -> LocaleResolution {
    LocaleResolution {
        language: default_language(),
        source,
        diagnostic,
        pseudolocale: false,
    }
}

fn default_language() -> LanguageIdentifier {
    DEFAULT_LOCALE
        .parse()
        .expect("the built-in default locale is valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(config: Option<&str>, lc_all: Option<&str>, lang: Option<&str>) -> LocaleResolution {
        resolve_locale(config, lc_all, None, lang, false, false)
    }

    #[test]
    fn explicit_config_wins_over_environment() {
        let got = resolve(Some("fr-FR"), Some("de-DE"), Some("ja-JP"));
        assert_eq!(got.language.to_string(), "fr-FR");
        assert_eq!(got.source, LocaleSource::Config);
        assert!(got.diagnostic.is_none());
    }

    #[test]
    fn auto_uses_lc_all_then_lang() {
        let lc_all = resolve(Some("auto"), Some("de-DE"), Some("ja-JP"));
        assert_eq!(lc_all.language.to_string(), "de-DE");
        assert_eq!(lc_all.source, LocaleSource::LcAll);

        let lang = resolve(Some("auto"), Some("  "), Some("ja-JP"));
        assert_eq!(lang.language.to_string(), "ja-JP");
        assert_eq!(lang.source, LocaleSource::Lang);
    }

    #[test]
    fn auto_uses_lc_messages_between_lc_all_and_lang() {
        let msgs = resolve_locale(
            Some("auto"),
            None,
            Some("ja_JP.UTF-8"),
            Some("en_US.UTF-8"),
            false,
            false,
        );
        assert_eq!(msgs.language.to_string(), "ja-JP");
        assert_eq!(msgs.source, LocaleSource::LcMessages);
        assert!(msgs.diagnostic.is_none());

        let all = resolve_locale(
            Some("auto"),
            Some("de-DE"),
            Some("ja-JP"),
            Some("en-US"),
            false,
            false,
        );
        assert_eq!(all.source, LocaleSource::LcAll, "LC_ALL beats LC_MESSAGES");

        let blank = resolve_locale(Some("auto"), None, Some(" "), Some("ja-JP"), false, false);
        assert_eq!(
            blank.source,
            LocaleSource::Lang,
            "empty LC_MESSAGES is skipped"
        );

        let config = resolve_locale(Some("fr-FR"), None, Some("ja-JP"), None, false, false);
        assert_eq!(config.source, LocaleSource::Config);
    }

    #[test]
    fn auto_normalizes_posix_environment_locales() {
        let lc_all = resolve(Some("auto"), Some("ja_JP.UTF-8"), Some("en_US.UTF-8"));
        assert_eq!(lc_all.language.to_string(), "ja-JP");
        assert_eq!(lc_all.source, LocaleSource::LcAll);
        assert!(lc_all.diagnostic.is_none());

        let lang = resolve(Some("auto"), None, Some("ja_JP@calendar"));
        assert_eq!(lang.language.to_string(), "ja-JP");
        assert_eq!(lang.source, LocaleSource::Lang);
        assert!(lang.diagnostic.is_none());
    }

    #[test]
    fn posix_c_locale_is_the_default_without_a_diagnostic() {
        for value in ["C", "C.UTF-8", "C.utf8", "POSIX"] {
            let got = resolve(Some("auto"), Some(value), Some("ja-JP"));
            assert_eq!(got.language.to_string(), DEFAULT_LOCALE, "{value}");
            assert_eq!(got.source, LocaleSource::LcAll, "{value}");
            assert!(got.diagnostic.is_none(), "{value}: {:?}", got.diagnostic);

            let got = resolve(Some("auto"), None, Some(value));
            assert_eq!(got.language.to_string(), DEFAULT_LOCALE, "{value}");
            assert_eq!(got.source, LocaleSource::Lang, "{value}");
            assert!(got.diagnostic.is_none(), "{value}: {:?}", got.diagnostic);

            let got = resolve_locale(
                Some("auto"),
                None,
                Some(value),
                Some("ja-JP"),
                false,
                false,
            );
            assert_eq!(got.language.to_string(), DEFAULT_LOCALE, "{value}");
            assert_eq!(got.source, LocaleSource::LcMessages, "{value}");
            assert!(got.diagnostic.is_none(), "{value}: {:?}", got.diagnostic);
        }
    }

    #[test]
    fn absent_and_empty_inputs_fall_back() {
        for got in [
            resolve(None, None, None),
            resolve(Some(""), Some("de-DE"), Some("ja-JP")),
            resolve(Some("auto"), Some(""), Some("")),
        ] {
            assert_eq!(got.language.to_string(), DEFAULT_LOCALE);
            assert_eq!(got.source, LocaleSource::Default);
        }
    }

    #[test]
    fn invalid_selected_input_degrades_with_a_diagnostic() {
        let got = resolve(Some("auto"), Some("not a locale"), Some("ja-JP"));
        assert_eq!(got.language.to_string(), DEFAULT_LOCALE);
        assert_eq!(got.source, LocaleSource::Default);
        assert!(got.diagnostic.as_deref().is_some_and(|message| {
            message.contains("not a locale") && message.contains(DEFAULT_LOCALE)
        }));
    }

    #[test]
    fn freeze_beats_every_input_and_the_pseudolocale() {
        let got = resolve_locale(
            Some("ja-JP"),
            Some("de-DE"),
            Some("it-IT"),
            Some("fr-FR"),
            true,
            true,
        );
        assert_eq!(got.language.to_string(), DEFAULT_LOCALE);
        assert_eq!(got.source, LocaleSource::Freeze);
        assert!(!got.pseudolocale);
    }

    #[test]
    fn pseudolocale_is_a_hook_not_a_selectable_language() {
        let requested = resolve_locale(Some("ja-JP"), None, None, None, false, true);
        assert!(requested.pseudolocale);
        assert_eq!(requested.source, LocaleSource::Pseudolocale);

        let configured = resolve(Some("en-XA"), None, None);
        assert!(!configured.pseudolocale);
        assert_eq!(configured.language.to_string(), "en-XA");
    }

    #[test]
    fn neutralize_bidi_controls_removes_every_formatting_control() {
        let controls = [
            '\u{061c}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
            '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ];
        let hostile: String = controls.into_iter().collect();
        assert_eq!(neutralize_bidi_controls(&hostile), "");
    }

    #[test]
    fn neutralize_bidi_controls_preserves_rtl_cjk_emoji_and_fluent_text() {
        let text = "שלום مرحبا 你好 🧭 { $name }";
        assert_eq!(neutralize_bidi_controls(text), text);
    }

    #[test]
    fn neutralize_bidi_controls_borrows_clean_input() {
        let text = "ordinary text";
        assert!(matches!(neutralize_bidi_controls(text), Cow::Borrowed(_)));
    }
}

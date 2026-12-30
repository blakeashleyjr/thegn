//! Typed localization adapter for bounded TUI chrome surfaces.
//!
//! This is the host's only bridge to the embedded core catalog. Draw sites pass
//! typed concepts and data here; every returned message performs exactly one
//! catalog lookup. Canonical action labels remain in [`crate::keymap::ActionSpec`]
//! for generated English help, and are used only when an id is provably absent
//! from the shipped action registry.

use std::borrow::Cow;
use std::collections::HashMap;

use crate::keymap::Mode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaletteText {
    Title,
    Badge,
    FilterPlaceholder,
    Move,
    Run,
    Dismiss,
    NewTerminal,
    NewFolder,
    SectionActions,
    SectionWorktrees,
    SectionFiles,
    SectionTerminalOutput,
    SectionPullRequests,
    SectionIssues,
    SectionSettings,
    SectionHelp,
    ModeActions,
    ModeHelp,
    ModeSettings,
    ModePullRequests,
    ModeIssues,
    ModeTerminalOutput,
}

impl PaletteText {
    const fn key(self) -> &'static str {
        match self {
            Self::Title => "palette-title",
            Self::Badge => "palette-badge",
            Self::FilterPlaceholder => "palette-filter-placeholder",
            Self::Move => "palette-footer-move",
            Self::Run => "palette-footer-run",
            Self::Dismiss => "palette-footer-dismiss",
            Self::NewTerminal => "palette-new-terminal",
            Self::NewFolder => "palette-new-folder",
            Self::SectionActions => "palette-section-actions",
            Self::SectionWorktrees => "palette-section-worktrees",
            Self::SectionFiles => "palette-section-files",
            Self::SectionTerminalOutput => "palette-section-terminal-output",
            Self::SectionPullRequests => "palette-section-pull-requests",
            Self::SectionIssues => "palette-section-issues",
            Self::SectionSettings => "palette-section-settings",
            Self::SectionHelp => "palette-section-help",
            Self::ModeActions => "palette-mode-actions",
            Self::ModeHelp => "palette-mode-help",
            Self::ModeSettings => "palette-mode-settings",
            Self::ModePullRequests => "palette-mode-pull-requests",
            Self::ModeIssues => "palette-mode-issues",
            Self::ModeTerminalOutput => "palette-mode-terminal-output",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatusText {
    Offline,
    Zoom,
    Maximized,
    Locked,
    Sync,
    NewFolderPrompt,
    NewWorkspacePrompt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HelpText {
    Title,
    SearchPlaceholder,
    NoMatches,
    Select,
    Open,
    Cancel,
    Browse,
    Read,
    Page,
    Search,
    Close,
    Scroll,
    Links,
    Follow,
    BackForward,
    Contents,
    Panel,
    BacklinksLabel,
}

impl HelpText {
    const fn key(self) -> &'static str {
        match self {
            Self::Title => "help-title",
            Self::SearchPlaceholder => "help-search-placeholder",
            Self::NoMatches => "help-no-matches",
            Self::Select => "help-hint-select",
            Self::Open => "help-hint-open",
            Self::Cancel => "help-hint-cancel",
            Self::Browse => "help-hint-browse",
            Self::Read => "help-hint-read",
            Self::Page => "help-hint-page",
            Self::Search => "help-hint-search",
            Self::Close => "help-hint-close",
            Self::Scroll => "help-hint-scroll",
            Self::Links => "help-hint-links",
            Self::Follow => "help-hint-follow",
            Self::BackForward => "help-hint-back-forward",
            Self::Contents => "help-hint-contents",
            Self::Panel => "help-hint-panel",
            Self::BacklinksLabel => "help-backlinks-label",
        }
    }
}

impl StatusText {
    const fn key(self) -> &'static str {
        match self {
            Self::Offline => "statusbar-offline",
            Self::Zoom => "statusbar-zoom",
            Self::Maximized => "statusbar-maximized",
            Self::Locked => "statusbar-locked",
            Self::Sync => "statusbar-sync",
            Self::NewFolderPrompt => "statusbar-new-folder-prompt",
            Self::NewWorkspacePrompt => "statusbar-new-workspace-prompt",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModeStyle {
    Full,
    Compact,
    Status,
}

pub(crate) fn palette(message: PaletteText) -> String {
    thegn_core::t!(message.key())
}

pub(crate) fn status(message: StatusText) -> String {
    thegn_core::t!(message.key())
}

pub(crate) fn help(message: HelpText) -> String {
    thegn_core::t!(message.key())
}

pub(crate) fn help_toc_more(count: usize) -> String {
    thegn_core::t!("help-toc-more", count = count as i64)
}

pub(crate) fn mode(mode: Mode, style: ModeStyle) -> String {
    let key = match (mode, style) {
        (Mode::Normal, ModeStyle::Full) => "statusbar-mode-normal-full",
        (Mode::VimNormal, ModeStyle::Full) => "statusbar-mode-vim-normal-full",
        (Mode::VimInsert, ModeStyle::Full) => "statusbar-mode-vim-insert-full",
        (Mode::Emacs, ModeStyle::Full) => "statusbar-mode-emacs-full",
        (Mode::Normal, ModeStyle::Compact) => "statusbar-mode-normal-compact",
        (Mode::VimNormal, ModeStyle::Compact) => "statusbar-mode-vim-normal-compact",
        (Mode::VimInsert, ModeStyle::Compact) => "statusbar-mode-vim-insert-compact",
        (Mode::Emacs, ModeStyle::Compact) => "statusbar-mode-emacs-compact",
        (Mode::Normal, ModeStyle::Status) => "statusbar-mode-normal-status",
        (Mode::VimNormal, ModeStyle::Status) => "statusbar-mode-vim-normal-status",
        (Mode::VimInsert, ModeStyle::Status) => "statusbar-mode-vim-insert-status",
        (Mode::Emacs, ModeStyle::Status) => "statusbar-mode-emacs-status",
    };
    thegn_core::t!(key)
}

pub(crate) fn loc(count: &str) -> String {
    let mut args = HashMap::new();
    args.insert(Cow::Borrowed("count"), count.into());
    thegn_core::i18n::lookup_with_args("statusbar-loc", &args)
}

pub(crate) fn disk_free(percent: u8) -> String {
    let mut args = HashMap::new();
    args.insert(Cow::Borrowed("percent"), i64::from(percent).into());
    thegn_core::i18n::lookup_with_args("statusbar-disk-free", &args)
}

pub(crate) fn palette_matches(count: usize) -> String {
    let locale = thegn_core::i18n::active_lang().language.as_str();
    let key = match thegn_core::i18n_format::plural_category(locale, count as i64) {
        thegn_core::i18n_format::PluralCategory::One => "palette-matches-one",
        thegn_core::i18n_format::PluralCategory::Other => "palette-matches-other",
    };
    let mut args = HashMap::new();
    args.insert(Cow::Borrowed("count"), (count as i64).into());
    thegn_core::i18n::lookup_with_args(key, &args)
}

/// What a zone (or an action) that a remote server cannot serve yet says, with
/// the issue that tracks it.
pub(crate) fn remote_gap(issue: &str) -> String {
    let mut args = HashMap::new();
    args.insert(Cow::Borrowed("issue"), issue.into());
    thegn_core::i18n::lookup_with_args("remote-gap", &args)
}

pub(crate) fn move_to_folder(folder: &str) -> String {
    let mut args = HashMap::new();
    args.insert(Cow::Borrowed("folder"), folder.into());
    thegn_core::i18n::lookup_with_args("palette-move-to-folder", &args)
}

/// Localized calendar month label. Invalid month numbers stay empty; current
/// `NaiveDate` callers only supply months in the range 1 through 12.
pub(crate) fn calendar_month(month: u32) -> String {
    let key = match month {
        1 => "calendar-month-january",
        2 => "calendar-month-february",
        3 => "calendar-month-march",
        4 => "calendar-month-april",
        5 => "calendar-month-may",
        6 => "calendar-month-june",
        7 => "calendar-month-july",
        8 => "calendar-month-august",
        9 => "calendar-month-september",
        10 => "calendar-month-october",
        11 => "calendar-month-november",
        12 => "calendar-month-december",
        _ => return String::new(),
    };
    thegn_core::t!(key)
}

/// Localized abbreviated month label used in compact date strings.
pub(crate) fn calendar_month_short(month: u32) -> String {
    let key = match month {
        1 => "calendar-month-january-short",
        2 => "calendar-month-february-short",
        3 => "calendar-month-march-short",
        4 => "calendar-month-april-short",
        5 => "calendar-month-may-short",
        6 => "calendar-month-june-short",
        7 => "calendar-month-july-short",
        8 => "calendar-month-august-short",
        9 => "calendar-month-september-short",
        10 => "calendar-month-october-short",
        11 => "calendar-month-november-short",
        12 => "calendar-month-december-short",
        _ => return String::new(),
    };
    thegn_core::t!(key)
}

/// Localized short weekday name, indexed Monday through Sunday.
pub(crate) fn calendar_weekday(weekday_from_monday: u32) -> String {
    let key = match weekday_from_monday {
        0 => "calendar-weekday-mon-short",
        1 => "calendar-weekday-tue-short",
        2 => "calendar-weekday-wed-short",
        3 => "calendar-weekday-thu-short",
        4 => "calendar-weekday-fri-short",
        5 => "calendar-weekday-sat-short",
        6 => "calendar-weekday-sun-short",
        _ => return String::new(),
    };
    thegn_core::t!(key)
}

/// Localized two-column weekday label for the calendar grid header.
pub(crate) fn calendar_weekday_header(weekday_from_monday: u32) -> String {
    let key = match weekday_from_monday {
        0 => "calendar-weekday-mon-two",
        1 => "calendar-weekday-tue-two",
        2 => "calendar-weekday-wed-two",
        3 => "calendar-weekday-thu-two",
        4 => "calendar-weekday-fri-two",
        5 => "calendar-weekday-sat-two",
        6 => "calendar-weekday-sun-two",
        _ => return String::new(),
    };
    thegn_core::t!(key)
}

/// Localize a shipped action id. An unknown id has no trustworthy catalog key,
/// so retain its caller-provided canonical label and emit one diagnostic.
pub(crate) fn action_label(id: &str, canonical: &str) -> String {
    let Some(spec) = crate::keymap::action_specs()
        .iter()
        .find(|spec| spec.id == id)
    else {
        thegn_core::msg::warn(&format!(
            "i18n: unregistered action id '{id}', using canonical label"
        ));
        return canonical.to_string();
    };
    thegn_core::t!(spec.message_key)
}

/// Read an argument-free proof-locale value for geometry tests without
/// mutating the process-global startup locale.
#[cfg(test)]
pub(crate) fn test_catalog_value(locale: &str, key: &str) -> String {
    let source = thegn_core::i18n_parity::SHIPPED_LOCALES
        .iter()
        .find(|source| source.locale == locale)
        .expect("shipped test locale")
        .source;
    source
        .lines()
        .find_map(|line| {
            line.strip_prefix(key)
                .and_then(|value| value.strip_prefix(" = "))
        })
        .expect("catalog key")
        .to_string()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn lookup(locale: &str, key: &str) -> String {
        test_catalog_value(locale, key)
    }

    #[test]
    fn japanese_catalog_observes_translated_action_and_status_labels() {
        let action = crate::keymap::action_specs()
            .iter()
            .find(|spec| spec.id == "new-worktree")
            .expect("registered action");
        assert_eq!(lookup("ja-JP", action.message_key), "新しいワークツリー");
        assert_eq!(lookup("ja-JP", StatusText::Offline.key()), "オフライン");
        assert_eq!(lookup("ja-JP", PaletteText::Title.key()), "ジャンプ");
    }

    #[test]
    fn calendar_name_catalog_entries_cover_english_and_japanese() {
        assert_eq!(lookup("en-US", "calendar-month-january"), "January");
        assert_eq!(lookup("ja-JP", "calendar-month-january"), "1月");
        assert_eq!(lookup("en-US", "calendar-month-january-short"), "Jan");
        assert_eq!(lookup("ja-JP", "calendar-month-january-short"), "1月");
        assert_eq!(lookup("en-US", "calendar-weekday-mon-short"), "Mon");
        assert_eq!(lookup("ja-JP", "calendar-weekday-mon-short"), "月");
        assert_eq!(lookup("en-US", "calendar-weekday-mon-two"), "Mo");
        assert_eq!(lookup("ja-JP", "calendar-weekday-mon-two"), "月");
    }

    #[test]
    fn help_overlay_labels_are_present_in_each_catalog() {
        let messages = [
            HelpText::Title,
            HelpText::SearchPlaceholder,
            HelpText::NoMatches,
            HelpText::Select,
            HelpText::Open,
            HelpText::Cancel,
            HelpText::Browse,
            HelpText::Read,
            HelpText::Page,
            HelpText::Search,
            HelpText::Close,
            HelpText::Scroll,
            HelpText::Links,
            HelpText::Follow,
            HelpText::BackForward,
            HelpText::Contents,
            HelpText::Panel,
            HelpText::BacklinksLabel,
        ];
        for source in thegn_core::i18n_parity::SHIPPED_LOCALES {
            for &message in &messages {
                assert!(
                    source
                        .source
                        .lines()
                        .any(|line| line.starts_with(&format!("{} =", message.key()))),
                    "{} is absent from {}",
                    message.key(),
                    source.locale
                );
            }
        }
        assert_eq!(lookup("en-US", HelpText::Title.key()), "help");
        assert_eq!(
            lookup("en-US", HelpText::SearchPlaceholder.key()),
            "search every page…"
        );
        assert_eq!(lookup("en-US", HelpText::NoMatches.key()), "no matches");
        assert_eq!(lookup("ja-JP", HelpText::Title.key()), "ヘルプ");
        assert_eq!(lookup("en-US", "help-toc-more"), "+{ $count } more");
        assert_eq!(lookup("ja-JP", "help-toc-more"), "+{ $count }件");
        assert_eq!(
            lookup("en-US", HelpText::BacklinksLabel.key()),
            "Referenced by"
        );
        assert_eq!(lookup("ja-JP", HelpText::BacklinksLabel.key()), "参照元");
    }

    #[test]
    fn palette_match_count_selects_singular_and_plural_keys() {
        assert_eq!(palette_matches(1), "1 match");
        assert_eq!(palette_matches(2), "2 matches");
    }

    #[test]
    fn every_action_has_a_unique_stable_catalog_key_in_each_locale() {
        let mut seen = BTreeSet::new();
        for spec in crate::keymap::action_specs() {
            assert_eq!(spec.message_key, format!("action-{}", spec.id));
            assert!(
                seen.insert(spec.message_key),
                "duplicate {}",
                spec.message_key
            );
            for source in thegn_core::i18n_parity::SHIPPED_LOCALES {
                assert!(
                    source
                        .source
                        .lines()
                        .any(|line| line.starts_with(&format!("{} =", spec.message_key))),
                    "{} is absent from {}",
                    spec.message_key,
                    source.locale
                );
            }
        }
    }

    #[test]
    fn unknown_actions_keep_the_canonical_user_facing_label() {
        assert_eq!(
            action_label("plugin-owned-action", "Plugin supplied label"),
            "Plugin supplied label"
        );
    }
}

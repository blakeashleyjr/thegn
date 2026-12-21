//! The account, environment bundle and identity picker.

use thegn_proto::control_dto::AccountVerificationStatus;
use thegn_proto::control_dto::{BindingKind, BindingsReply};

const VERIFICATION_STALE_AFTER_MS: i64 = 5 * 60 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerMode {
    Account,
    Bundle,
    Identity,
}

impl PickerMode {
    pub fn kind(self) -> BindingKind {
        match self {
            Self::Account => BindingKind::Account,
            Self::Bundle => BindingKind::Bundle,
            Self::Identity => BindingKind::Identity,
        }
    }
    pub fn title(self) -> &'static str {
        match self {
            Self::Account => "Switch account",
            Self::Bundle => "Switch environment bundle",
            Self::Identity => "Switch identity",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BindingsState {
    pub worktree: String,
    pub mode: Option<PickerMode>,
    pub provider: Option<String>,
    pub data: Option<BindingsReply>,
    pub filter: crate::ui::text_input::TextInput,
    pub selected: usize,
    pub top: usize,
    pub error: Option<String>,
    pub busy: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    /// What the row shows.
    pub name: String,
    /// `None` clears a bundle or identity override.
    pub value: Option<String>,
    pub active: bool,
    pub disabled_reason: Option<String>,
    pub provider: Option<String>,
}

/// How a row's second line reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetailTone {
    /// Context: muted.
    Quiet,
    /// Something is wrong with this choice (not signed in): a warning.
    Warn,
}

impl Choice {
    /// The row's second line, and how it is toned. Every row has one: the
    /// rows are two lines tall, and a row that says nothing about its state
    /// leaves the reader guessing what "available" means.
    pub fn detail(&self) -> (String, DetailTone) {
        if let Some(reason) = &self.disabled_reason {
            // A named account that cannot be used is a problem; the provider
            // default simply is what it is.
            let tone = if self.value.is_some() {
                DetailTone::Warn
            } else {
                DetailTone::Quiet
            };
            return (reason.clone(), tone);
        }
        let text = match (&self.value, self.active) {
            (_, true) => "In use for this worktree",
            (None, false) => "Clears the override and inherits the default",
            (Some(_), false) => "Available",
        };
        (text.into(), DetailTone::Quiet)
    }
}

impl BindingsState {
    pub fn hash_into(&self, h: &mut crate::ui::hash::InputHasher) {
        h.put(&self.worktree)
            .put(&format!("{:?}", self.mode))
            .put(&self.provider)
            .put(&self.filter.text())
            .put(&self.selected)
            .put(&self.top)
            .put(&self.error)
            .put(&self.busy);
        if let Some(data) = &self.data {
            h.put(&data.worktree);
            if let Some(check) = &data.verification {
                h.put(&check.provider)
                    .put(&check.account)
                    .put(&check.client)
                    .put(&check.checked_at_ms)
                    .put(&format!("{:?}", check.status));
            }
            for a in &data.accounts {
                h.put(&a.provider).put(&a.active);
                for c in &a.accounts {
                    h.put(&c.name).put(&c.authed);
                }
            }
            h.put(&data.bundles.active)
                .put(&data.bundles.names)
                .put(&data.identities.active)
                .put(&data.identities.names);
        }
    }

    pub fn choices(&self) -> Vec<Choice> {
        let (Some(mode), Some(data)) = (self.mode, self.data.as_ref()) else {
            return Vec::new();
        };
        let mut rows: Vec<Choice> = match mode {
            PickerMode::Account => data
                .accounts
                .iter()
                .filter(|a| self.provider.as_deref().is_none_or(|p| p == a.provider))
                .flat_map(|a| {
                    let default = std::iter::once(Choice {
                        name: "Provider default".into(),
                        value: None,
                        active: a.active.is_none(),
                        disabled_reason: Some("The provider default cannot be changed here".into()),
                        provider: Some(a.provider.clone()),
                    });
                    default.chain(a.accounts.iter().map(move |c| Choice {
                        name: c.name.clone(),
                        value: Some(c.name.clone()),
                        active: a.active.as_deref() == Some(c.name.as_str()),
                        disabled_reason: (!c.authed).then(|| "Not signed in".into()),
                        provider: Some(a.provider.clone()),
                    }))
                })
                .collect(),
            PickerMode::Bundle => std::iter::once(Choice {
                name: "Use workspace default".into(),
                value: None,
                active: data.bundles.active.is_none(),
                disabled_reason: None,
                provider: None,
            })
            .chain(data.bundles.names.iter().map(|name| Choice {
                name: name.clone(),
                value: Some(name.clone()),
                active: data.bundles.active.as_deref() == Some(name),
                disabled_reason: None,
                provider: None,
            }))
            .collect(),
            PickerMode::Identity => std::iter::once(Choice {
                name: "Use workspace default".into(),
                value: None,
                active: data.identities.active.is_none(),
                disabled_reason: None,
                provider: None,
            })
            .chain(data.identities.names.iter().map(|name| Choice {
                name: name.clone(),
                value: Some(name.clone()),
                active: data.identities.active.as_deref() == Some(name),
                disabled_reason: None,
                provider: None,
            }))
            .collect(),
        };
        let q = self.filter.text().to_lowercase();
        if !q.is_empty() {
            rows.retain(|r| {
                r.name.to_lowercase().contains(&q)
                    || r.provider
                        .as_ref()
                        .is_some_and(|p| p.to_lowercase().contains(&q))
            });
        }
        rows
    }

    /// The checked identity and result, including whether the cached result is
    /// older than the UI freshness window.
    pub fn verification_detail(&self, now_ms: i64) -> Option<(String, DetailTone)> {
        let check = self.data.as_ref()?.verification.as_ref()?;
        let status = match check.status {
            AccountVerificationStatus::Healthy => "healthy",
            AccountVerificationStatus::AuthenticationFailed => "authentication failed",
            AccountVerificationStatus::PermissionDenied => "permission denied",
            AccountVerificationStatus::NetworkFailure => "network failure",
            AccountVerificationStatus::Unknown => "unknown",
        };
        let stale = now_ms.saturating_sub(check.checked_at_ms) > VERIFICATION_STALE_AFTER_MS;
        Some((
            format!(
                "{} account {} via {} · checked {} ms{} · {}",
                check.provider,
                check.account,
                check.client,
                check.checked_at_ms,
                if stale { " · stale" } else { "" },
                status
            ),
            if check.status == AccountVerificationStatus::Healthy && !stale {
                DetailTone::Quiet
            } else {
                DetailTone::Warn
            },
        ))
    }

    /// Where the selection starts: the choice in use when it can be chosen
    /// (the row you came to change), else the first choice that can be.
    /// Choices that cannot be applied (a provider default, an account not
    /// signed in) are never where the selection lands.
    pub fn initial_selection(&self) -> usize {
        let rows = self.choices();
        rows.iter()
            .position(|c| c.active && c.disabled_reason.is_none())
            .or_else(|| rows.iter().position(|c| c.disabled_reason.is_none()))
            .unwrap_or(0)
    }

    /// The first choice that can be applied (Home).
    pub fn initial_selection_from_top(&self) -> usize {
        self.choices()
            .iter()
            .position(|c| c.disabled_reason.is_none())
            .unwrap_or(0)
    }

    /// Move the selection by `delta` rows (wrapping), skipping choices that
    /// cannot be applied.
    pub fn move_selection(&mut self, delta: isize, visible: usize) {
        let rows = self.choices();
        let n = rows.len() as isize;
        if n == 0 {
            return;
        }
        let dir = if delta < 0 { -1 } else { 1 };
        // A page or more moves that many rows, then settles on the next
        // choice that can be applied in the direction of travel.
        let mut at = (self.selected as isize + delta).rem_euclid(n);
        for _ in 0..n {
            if rows[at as usize].disabled_reason.is_none() {
                self.selected = at as usize;
                self.keep_visible(visible);
                return;
            }
            at = (at + dir).rem_euclid(n);
        }
        // Nothing can be applied: the selection still moves, to be seen.
        self.selected = (self.selected as isize + delta).rem_euclid(n) as usize;
        self.keep_visible(visible);
    }

    pub fn keep_visible(&mut self, visible: usize) {
        let visible = visible.max(1);
        if self.selected < self.top {
            self.top = self.selected;
        } else if self.selected >= self.top.saturating_add(visible) {
            self.top = self.selected + 1 - visible;
        }
        self.top = self.top.min(self.choices().len().saturating_sub(visible));
    }

    pub fn scroll(&mut self, delta: isize, visible: usize) {
        let max = self.choices().len().saturating_sub(visible.max(1));
        self.top = (self.top as isize + delta).clamp(0, max as isize) as usize;
        let last = self
            .choices()
            .len()
            .saturating_sub(1)
            .min(self.top.saturating_add(visible.max(1) - 1));
        self.selected = self.selected.clamp(self.top, last);
    }

    pub fn selected_choice(&self) -> Option<Choice> {
        self.choices().get(self.selected).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_proto::control_dto::{
        AccountBindings, AccountChoice, AccountVerification, AccountVerificationStatus,
        NamedBindings,
    };

    fn state(mode: PickerMode) -> BindingsState {
        BindingsState {
            mode: Some(mode),
            data: Some(BindingsReply {
                worktree: "/repo/wt".into(),
                accounts: vec![AccountBindings {
                    provider: "claude".into(),
                    active: Some("work".into()),
                    accounts: vec![
                        AccountChoice {
                            name: "work".into(),
                            authed: true,
                        },
                        AccountChoice {
                            name: "home".into(),
                            authed: false,
                        },
                    ],
                }],
                bundles: NamedBindings {
                    active: Some("dev".into()),
                    names: vec!["dev".into(), "prod".into()],
                },
                identities: NamedBindings {
                    active: None,
                    names: vec!["personal".into()],
                },
                verification: None,
            }),
            ..BindingsState::default()
        }
    }

    #[test]
    fn choices_filter_mark_active_and_explain_disabled_accounts() {
        let mut s = state(PickerMode::Account);
        let rows = s.choices();
        let named = |n: &str| rows.iter().find(|r| r.name == n).expect(n).clone();
        assert!(named("work").active && named("work").disabled_reason.is_none());
        assert!(!named("home").active);
        assert_eq!(
            named("home").disabled_reason.as_deref(),
            Some("Not signed in")
        );
        assert!(
            !named("Provider default").active,
            "an explicit account is active, so the provider default is not"
        );
        s.filter.set_text("hom");
        s.top = 0;
        assert_eq!(s.choices().len(), 1);
    }

    #[test]
    fn every_row_has_a_second_line_and_only_unusable_named_accounts_warn() {
        let rows = state(PickerMode::Account).choices();
        let named = |n: &str| rows.iter().find(|r| r.name == n).expect(n).detail();
        assert_eq!(
            named("home"),
            ("Not signed in".into(), DetailTone::Warn),
            "a named account that cannot be used is a warning"
        );
        assert_eq!(named("work").0, "In use for this worktree");
        assert_eq!(named("work").1, DetailTone::Quiet);
        let default = named("Provider default");
        assert_eq!(default.1, DetailTone::Quiet, "the default is not a fault");
        assert!(default.0.contains("cannot be changed"));
        let bundles = state(PickerMode::Bundle).choices();
        assert_eq!(bundles[2].detail().0, "Available");
        assert!(bundles[0].detail().0.contains("inherits"));
    }

    #[test]
    fn bundles_and_identities_mark_the_current_value() {
        let bundles = state(PickerMode::Bundle).choices();
        assert!(bundles[1].active);
        assert_eq!(bundles[0].value, None);
        assert!(state(PickerMode::Identity).choices()[0].active);
    }

    #[test]
    fn the_selection_starts_on_the_choice_in_use_and_skips_what_cannot_be_applied() {
        let mut s = state(PickerMode::Account);
        // Rows: claude default (cannot), work (active), home (not signed in).
        assert!(s.choices()[0].disabled_reason.is_some());
        assert_eq!(s.initial_selection(), 1, "the account in use");
        s.selected = 1;
        s.move_selection(1, 3);
        assert_eq!(s.selected, 1, "the only choice that can be applied");
        s.move_selection(-1, 3);
        assert_eq!(s.selected, 1);
        let mut bundles = state(PickerMode::Bundle);
        assert_eq!(bundles.initial_selection(), 1, "the active bundle");
        bundles.selected = 1;
        bundles.move_selection(1, 3);
        assert_eq!(bundles.selected, 2);
        bundles.move_selection(1, 3);
        assert_eq!(bundles.selected, 0, "wraps to the first choice");
        let mut none = BindingsState {
            mode: Some(PickerMode::Account),
            data: Some(BindingsReply {
                worktree: String::new(),
                accounts: vec![AccountBindings {
                    provider: "codex".into(),
                    active: None,
                    accounts: vec![AccountChoice {
                        name: "old".into(),
                        authed: false,
                    }],
                }],
                bundles: NamedBindings::default(),
                identities: NamedBindings::default(),
                verification: None,
            }),
            ..BindingsState::default()
        };
        assert_eq!(
            none.initial_selection(),
            0,
            "nothing can be applied: the first row"
        );
        none.move_selection(1, 3);
        assert!(none.selected < 2);
    }

    #[test]
    fn selection_wraps_and_empty_lists_stay_at_zero() {
        let mut s = state(PickerMode::Bundle);
        s.move_selection(-1, 2);
        assert_eq!(s.selected, 2);
        assert_eq!(s.top, 1, "the selection remains in the visible window");
        let mut empty = BindingsState {
            mode: Some(PickerMode::Bundle),
            data: Some(BindingsReply {
                worktree: String::new(),
                accounts: Vec::new(),
                bundles: NamedBindings::default(),
                identities: NamedBindings::default(),
                verification: None,
            }),
            ..BindingsState::default()
        };
        empty.move_selection(1, 2);
        assert_eq!(empty.selected, 0);
    }

    #[test]
    fn verification_detail_identifies_account_client_status_and_staleness() {
        let mut s = state(PickerMode::Account);
        s.data.as_mut().unwrap().verification = Some(AccountVerification {
            provider: "linear".into(),
            account: "work-linear".into(),
            client: "linear".into(),
            checked_at_ms: 1_000,
            status: AccountVerificationStatus::AuthenticationFailed,
        });
        let (detail, tone) = s.verification_detail(2_000).unwrap();
        assert_eq!(
            detail,
            "linear account work-linear via linear · checked 1000 ms · authentication failed"
        );
        assert_eq!(tone, DetailTone::Warn);

        let (stale, _) = s.verification_detail(302_001).unwrap();
        assert!(stale.contains("· stale"), "{stale}");
    }
}

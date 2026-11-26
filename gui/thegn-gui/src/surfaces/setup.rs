//! The native GUI setup walkthrough.
//!
//! This first slice supplies the shared TUI wizard's step order and a
//! cancellable, resumable surface. Daemon configuration steps are read-only
//! until the control API grows the matching typed setup operations. Appearance
//! hands off to the GUI's existing settings surface.

use crate::ui::hash::InputHasher;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Welcome,
    Paths,
    Forge,
    Issues,
    Hosts,
    Sandbox,
    Appearance,
    Tour,
}

impl Step {
    pub const ALL: [Self; 8] = [
        Self::Welcome,
        Self::Paths,
        Self::Forge,
        Self::Issues,
        Self::Hosts,
        Self::Sandbox,
        Self::Appearance,
        Self::Tour,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Welcome => "Welcome",
            Self::Paths => "Worktree paths",
            Self::Forge => "Forge account",
            Self::Issues => "Issue tracker",
            Self::Hosts => "Remote hosts",
            Self::Sandbox => "Sandbox",
            Self::Appearance => "Appearance",
            Self::Tour => "Getting started",
        }
    }

    pub fn body(self) -> &'static str {
        match self {
            Self::Welcome => {
                "Walk through the main Thegn setup areas. You can leave at any time and resume here later."
            }
            Self::Paths => {
                "Worktree and repository paths are managed by the daemon. Setup writes are not exposed to this GUI yet."
            }
            Self::Forge => {
                "Forge credentials are managed by the daemon and its secret store. No credential is requested or saved here."
            }
            Self::Issues => {
                "Issue tracker accounts are managed by the daemon. The GUI setup operation is not available yet."
            }
            Self::Hosts => {
                "Host setup requires the daemon's validated host and reachability operations, which are not exposed to this GUI yet."
            }
            Self::Sandbox => {
                "Sandbox choices require daemon-side validation. Open the TUI setup wizard to configure them for now."
            }
            Self::Appearance => {
                "Appearance is a client preference. Open Settings to change the theme, font, latency, or key behavior."
            }
            Self::Tour => {
                "The setup walkthrough is complete. Daemon configuration steps remain available from the TUI until the control API supports them."
            }
        }
    }
}

/// Resumable progress for the setup walkthrough. `visited` records navigation
/// only; it does not claim that a daemon setting was written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupState {
    pub current: usize,
    pub visited: u8,
    /// Focused control: Back, Continue, Cancel, then the optional appearance
    /// handoff on that step.
    pub focused: u8,
}

impl Default for SetupState {
    fn default() -> Self {
        Self {
            current: 0,
            visited: 0,
            focused: 1,
        }
    }
}

impl SetupState {
    pub fn step(&self) -> Step {
        Step::ALL[self.current.min(Step::ALL.len() - 1)]
    }

    pub fn back(&mut self) {
        self.current = self.current.saturating_sub(1);
        self.clamp_focus();
    }

    pub fn focus_next(&mut self, reverse: bool) {
        let count = if self.step() == Step::Appearance {
            4
        } else {
            3
        };
        let mut next = self.focused as usize;
        for _ in 0..count {
            next = if reverse {
                (next + count - 1) % count
            } else {
                (next + 1) % count
            };
            if self.step() != Step::Welcome || next != 0 {
                self.focused = next as u8;
                return;
            }
        }
    }

    pub fn focused_action(&self) -> u8 {
        match self.focused {
            0 => 10,
            2 => 12,
            3 if self.step() == Step::Appearance => 13,
            _ => 11,
        }
    }

    /// Move to the next step; `false` when already on the last one.
    pub fn advance(&mut self) -> bool {
        self.visited |= 1 << self.current.min(7);
        if self.current + 1 < Step::ALL.len() {
            self.current += 1;
            self.clamp_focus();
            true
        } else {
            false
        }
    }

    fn clamp_focus(&mut self) {
        let count = if self.step() == Step::Appearance {
            4
        } else {
            3
        };
        self.focused = self.focused.min((count - 1) as u8);
        if self.step() == Step::Welcome && self.focused == 0 {
            self.focused = 1;
        }
    }

    pub fn hash_into(&self, h: &mut InputHasher) {
        h.put(&self.current).put(&self.visited).put(&self.focused);
    }
}

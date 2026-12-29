//! The generated environment-variables help page.
//!
//! Built at runtime from [`crate::env_contract::REGISTRY`], so the page cannot
//! drift from the names the code uses.

use std::fmt::Write as _;

use super::config_ref::escape_wikilinks;
use crate::env_contract::{EnvClass, EnvVar, REGISTRY};

/// The page id the generated reference is registered under.
pub const PAGE_ID: &str = "environment-variables";

const SECTIONS: &[(EnvClass, &str, &str)] = &[
    (
        EnvClass::Public,
        "Variables you can set",
        "Set these in the environment that starts thegn.",
    ),
    (
        EnvClass::Child,
        "Variables thegn sets",
        "thegn sets these on the shells, agents, hooks and helpers it starts. \
         Read them; do not set them. `THEGN_CONTRACT` is present on every \
         daemon session and agent launch, and its value changes when a \
         variable that extensions read changes meaning.",
    ),
    (
        EnvClass::Overlay,
        "Older config overrides",
        "Each of these overrides one setting. They keep working, but no new \
         ones are added: prefer the `THEGN__SECTION__KEY` form.",
    ),
];

/// The generated page. Test-only variables are left out.
pub fn page() -> String {
    let mut out = format!(
        "---\n\
         id: {PAGE_ID}\n\
         title: Environment variables\n\
         parent: configuration\n\
         order: 100\n\
         generated: true\n\
         ---\n\n\
         # Environment variables\n\n"
    );
    out.push_str(
        "## Set any config key\n\n\
         `THEGN__SECTION__KEY` sets the config key `section.key`: two \
         underscores separate the parts, so `THEGN__THEME__ACCENT=cyan` sets \
         `theme.accent`. The value has the same form as with `--set`. \
         [[configuration]] gives the order of precedence and the keys that \
         can only be set in a config file or with `--set`.\n",
    );
    for (class, title, intro) in SECTIONS {
        write!(out, "\n## {title}\n\n{intro}\n\n").expect("writing to String cannot fail");
        for EnvVar { name, doc, .. } in REGISTRY.iter().filter(|var| var.class == *class) {
            writeln!(out, "- `{name}` — {}", escape_wikilinks(doc))
                .expect("writing to String cannot fail");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_lists_every_variable_except_test_only_ones() {
        let page = page();
        for var in REGISTRY {
            assert_eq!(
                page.contains(&format!("- `{}` — ", var.name)),
                var.class != EnvClass::Test,
                "{}",
                var.name
            );
        }
    }
}

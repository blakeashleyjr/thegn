//! The yazi [`FileManager`] provider: a private, version-pinned build with a
//! private config dir, fully isolated from the user's system yazi.
//!
//! - binary: `THEGN_YAZI_BIN` (wired by Nix to the pinned `thegn-yazi`), else
//!   `yazi` on PATH — unless `[drawer] command` overrides it.
//! - config: `YAZI_CONFIG_HOME` = `<thegn-dir>/yazi` by default, seeded once
//!   from the bundled defaults below and never overwritten. Only the derived
//!   `theme.toml` is regenerated, from the thegn accent, so the drawer matches
//!   the palette.
//!
//! Every yazi-specific fact lives here — the seeding, the managed
//! image-preview/git-status blocks, the vendored `git.yazi` and drawer-control
//! plugins, and the `OSC 5379` control grammar — so the generic drawer code
//! never names yazi (the vendor-isolation guard in `thegn-host`).

use super::{DrawerCmd, DrawerSpawn, FileManager, FileManagerCaps};
use crate::config::Config;
use crate::seam::{Probe, ProbeReport};
use crate::util;
use std::path::{Path, PathBuf};

/// Bundled yazi config, embedded in the binary and seeded at first launch.
const YAZI_TOML: &str = include_str!("../../../../config/yazi/yazi.toml");
const KEYMAP_TOML: &str = include_str!("../../../../config/yazi/keymap.toml");
/// The managed yazi.toml block that disables image preview/preload helpers.
const IMAGE_POLICY_BEGIN: &str = "# BEGIN THEGN MANAGED IMAGE PREVIEW POLICY";
const IMAGE_POLICY_END: &str = "# END THEGN MANAGED IMAGE PREVIEW POLICY";
const IMAGE_POLICY_BLOCK: &str = r#"# BEGIN THEGN MANAGED IMAGE PREVIEW POLICY
# Keep image preview helpers such as ueberzugpp out of the default drawer. Text
# previews still work; set [drawer].image_previews = true to remove this block
# from the private generated config.
[plugin]
prepend_previewers = [
  { mime = "image/*", run = "noop" },
]
prepend_preloaders = [
  { mime = "image/*", run = "noop" },
]
# END THEGN MANAGED IMAGE PREVIEW POLICY"#;
/// `theme.toml` with an `{{ACCENT}}` placeholder (an `#rrggbb`), filled per-open.
const THEME_TMPL: &str = include_str!("../../../../config/yazi/theme.toml");

/// The vendored `git.yazi` plugin (MIT, yazi-rs), seeded so the drawer can show
/// git status as a linemode (item 606).
const GIT_PLUGIN_LUA: &str = include_str!("../../../../config/yazi/plugins/git.yazi/main.lua");

/// The drawer-control plugins: tiny emitters that write thegn's private
/// `OSC 5379` command on yazi's own PTY so the host can drive the chrome while
/// yazi keeps ownership of every key (see `keymap.toml` + the seam's `control`).
/// Derived state — always refreshed like `git.yazi`, never user config.
const DRAWER_PLUGINS: &[(&str, &str)] = &[
    (
        "tg-drawer-close.yazi",
        include_str!("../../../../config/yazi/plugins/tg-drawer-close.yazi/main.lua"),
    ),
    (
        "tg-drawer-editor.yazi",
        include_str!("../../../../config/yazi/plugins/tg-drawer-editor.yazi/main.lua"),
    ),
];
const GIT_POLICY_BEGIN: &str = "# BEGIN THEGN MANAGED GIT STATUS POLICY";
const GIT_POLICY_END: &str = "# END THEGN MANAGED GIT STATUS POLICY";
/// `prepend_fetchers` registering the git plugin. Array-of-tables syntax so it
/// extends the existing `[plugin]` table (the image policy block) without a
/// duplicate-table TOML error. No `id` field — the pinned yazi is > v26.1.22.
const GIT_FETCHERS_BLOCK: &str = r#"# BEGIN THEGN MANAGED GIT STATUS POLICY
# Show git status as a drawer linemode (item 606): the vendored git.yazi plugin
# under plugins/ is registered as a fetcher here and initialised in init.lua.
# Set [drawer].git_status = false to remove this block from the generated config.
[[plugin.prepend_fetchers]]
url = "*"
run = "git"

[[plugin.prepend_fetchers]]
url = "*/"
run = "git"
# END THEGN MANAGED GIT STATUS POLICY"#;
const GIT_INIT_BEGIN: &str = "-- BEGIN THEGN MANAGED GIT STATUS INIT";
const GIT_INIT_END: &str = "-- END THEGN MANAGED GIT STATUS INIT";
const GIT_INIT_BLOCK: &str = r#"-- BEGIN THEGN MANAGED GIT STATUS INIT
require("git"):setup { order = 1500 }
-- END THEGN MANAGED GIT STATUS INIT"#;

/// The yazi [`FileManager`]: a private, seeded config home plus the pinned
/// binary. Constructed from config by [`super::file_manager_for`]; holds the
/// resolved facts so its [`Probe`] needs no config.
pub struct Yazi {
    bin: String,
    /// The private `YAZI_CONFIG_HOME`, or `None` for the user's own config
    /// (`config_home = "system"`) — the isolation-off mode, which disables
    /// every seeded integration.
    config_home: Option<PathBuf>,
    accent: String,
    git_status: bool,
    image_previews: bool,
}

impl Yazi {
    /// Resolve the yazi provider from config: binary, private config home,
    /// accent, and the two integration flags.
    pub fn from_cfg(cfg: &Config) -> Self {
        Yazi {
            bin: bin(cfg),
            config_home: config_home(cfg),
            accent: cfg.accent_hex(),
            git_status: cfg.drawer.git_status,
            image_previews: cfg.drawer.image_previews,
        }
    }

    /// Whether thegn manages a private config home (every seeded integration —
    /// theming, git status, the image policy, the control plugins — depends on
    /// this; `config_home = "system"` runs a bare yazi with none of them).
    fn isolated(&self) -> bool {
        self.config_home.is_some()
    }
}

impl Probe for Yazi {
    fn probe(&self) -> ProbeReport {
        let mode = match &self.config_home {
            Some(dir) => format!("private {}", dir.display()),
            None => "system (user's own yazi config; no seeding)".to_string(),
        };
        ProbeReport::new(super::SEAM, "yazi", super::binary_availability(&self.bin))
            .with_caps(&self.caps())
            .note(format!("binary: {}", self.bin))
            .note(format!("config-home: {mode}"))
    }
}

impl FileManager for Yazi {
    fn id(&self) -> &'static str {
        "yazi"
    }

    fn caps(&self) -> FileManagerCaps {
        let isolated = self.isolated();
        FileManagerCaps {
            // The git linemode is active only when both isolated and enabled.
            git_status: isolated && self.git_status,
            // Theming, the control channel, and the image policy are all seeded
            // into (and only meaningful in) the private config.
            themed: isolated,
            control_channel: isolated,
            config_isolation: isolated,
            image_policy: isolated,
        }
    }

    fn spawn_spec(&self, cwd: &Path) -> DrawerSpawn {
        let mut env = Vec::new();
        if let Some(dir) = &self.config_home {
            env.push((
                "YAZI_CONFIG_HOME".to_string(),
                dir.to_string_lossy().into_owned(),
            ));
        }
        DrawerSpawn {
            argv: vec![self.bin.clone()],
            env,
            cwd: Some(cwd.to_path_buf()),
        }
    }

    fn prepare(&self) -> Option<PathBuf> {
        let dir = self.config_home.clone()?;
        // best-effort, and so is EVERY write reachable from here (`seed_all` and
        // the `apply_*`/`seed_once`/`write_theme` helpers it drives). This whole
        // chain seeds a PRIVATE, regenerable yazi config: nothing it writes is
        // user data, and yazi runs perfectly well from its own defaults if none
        // of it lands. A read-only or full `$XDG_STATE_HOME` must therefore
        // degrade to "the drawer opens unthemed" — never to a failed drawer
        // open, and never to an error the user has no action to take on. The
        // per-site comments below note only what each individual failure costs.
        let _ = std::fs::create_dir_all(&dir);
        seed_all(&dir, &self.accent, self.image_previews, self.git_status);
        Some(dir)
    }

    fn apply_theme(&self, dir: &Path) {
        write_theme(dir, &self.accent);
    }

    fn control(&self, bytes: &[u8]) -> Option<DrawerCmd> {
        super::scan_drawer_control(bytes)
    }

    fn controls(&self, bytes: &[u8]) -> Vec<DrawerCmd> {
        super::scan_drawer_controls(bytes)
    }
}

/// The file manager the drawer runs: an explicit `[drawer] command`, else the
/// pinned yazi (`THEGN_YAZI_BIN`), else `yazi` on PATH.
pub fn bin(cfg: &Config) -> String {
    resolve_bin(&cfg.drawer.command, std::env::var("THEGN_YAZI_BIN").ok())
}

/// Pure binary resolution: a non-blank configured command wins, else the pinned
/// `THEGN_YAZI_BIN`, else `yazi` on PATH.
fn resolve_bin(configured: &str, env_bin: Option<String>) -> String {
    let configured = configured.trim();
    if !configured.is_empty() {
        return configured.to_string();
    }
    env_bin.unwrap_or_else(|| "yazi".into())
}

/// The drawer yazi's private config dir (`YAZI_CONFIG_HOME`), or `None` to use
/// the user's own system config. Empty config ⇒ `<thegn-dir>/yazi` (honors
/// `THEGN_DIR`, so dev/test instances stay isolated); "system"/"none" ⇒
/// `None`; anything else is used verbatim (tilde-expanded).
pub fn config_home(cfg: &Config) -> Option<PathBuf> {
    let v = cfg.drawer.config_home.trim();
    if v.eq_ignore_ascii_case("system") || v.eq_ignore_ascii_case("none") {
        return None;
    }
    if v.is_empty() {
        return Some(util::thegn_dir().join("yazi"));
    }
    Some(PathBuf::from(util::expand_tilde(v)))
}

/// Seed/refresh every managed file into `dir`: the bundled `yazi.toml`, the
/// image-preview and git-status policy blocks, the drawer-control plugins, the
/// bundled keymap, and the accent-derived theme. Driven from [`Yazi::prepare`].
fn seed_all(dir: &Path, accent: &str, image_previews: bool, git_status: bool) {
    seed_once(dir, "yazi.toml", YAZI_TOML);
    apply_image_preview_policy(dir, image_previews);
    apply_git_status_policy(dir, git_status);
    apply_drawer_control(dir);
    seed_once(dir, "keymap.toml", KEYMAP_TOML);
    write_theme(dir, accent);
}

/// (Re)write the drawer-control plugins (derived state) and migrate a stale
/// keymap: earlier builds seeded `keymap.toml` bindings that shelled out to
/// removed `thegn files`/`thegn tool` subcommands. `keymap.toml` is
/// seed-once (user-editable), so drop it when it still carries those dead
/// commands — the caller's `seed_once` then rewrites the current, plugin-based
/// bindings. A user's own keymap (without those strings) is left untouched.
fn apply_drawer_control(dir: &Path) {
    let pdir = dir.join("plugins");
    for (name, lua) in DRAWER_PLUGINS {
        let p = pdir.join(name);
        // best-effort (see `prepare`): no plugin dir/file ⇒ the drawer-control
        // keybindings are inert, the drawer itself still works.
        let _ = std::fs::create_dir_all(&p);
        let _ = std::fs::write(p.join("main.lua"), lua);
    }
    let keymap = dir.join("keymap.toml");
    if let Ok(body) = std::fs::read_to_string(&keymap)
        && (body.contains("thegn files") || body.contains("thegn tool"))
    {
        // best-effort (see `prepare`): a stale keymap that survives just keeps
        // binding dead subcommands — the migration retries on the next prepare.
        let _ = std::fs::remove_file(&keymap);
    }
}

/// Add or remove thegn's managed git-status integration (item 606). When
/// enabled: (re)write the vendored `git.yazi` plugin (derived state), register
/// its fetchers in `yazi.toml`, and initialise it in `init.lua`. When disabled:
/// strip the managed blocks (the plugin files are left in place, inert without
/// the fetcher). Best-effort — failures just leave git status off.
fn apply_git_status_policy(dir: &Path, enabled: bool) {
    let toml = dir.join("yazi.toml");
    let init = dir.join("init.lua");
    if enabled {
        let pdir = dir.join("plugins").join("git.yazi");
        // best-effort (see `prepare`): failure leaves git status off, which is
        // exactly the `enabled = false` behaviour.
        let _ = std::fs::create_dir_all(&pdir);
        // The plugin is vendored, not user config: always refresh it so a pinned
        // yazi/plugin bump lands (mirrors theme.toml's regenerate-always policy).
        let _ = std::fs::write(pdir.join("main.lua"), GIT_PLUGIN_LUA);
        ensure_managed_block(&toml, GIT_POLICY_BEGIN, GIT_FETCHERS_BLOCK);
        ensure_managed_block(&init, GIT_INIT_BEGIN, GIT_INIT_BLOCK);
    } else {
        remove_managed_block(&toml, GIT_POLICY_BEGIN, GIT_POLICY_END);
        remove_managed_block(&init, GIT_INIT_BEGIN, GIT_INIT_END);
    }
}

/// Append a `begin..end`-delimited managed block to `path` (creating the file if
/// absent) when it isn't already present. Idempotent: a present block is left
/// untouched so user edits around it survive.
fn ensure_managed_block(path: &Path, begin: &str, block: &str) {
    let body = match std::fs::read_to_string(path) {
        Ok(body) => body,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => return,
    };
    if find_marker_line(&body, begin).is_some() {
        return;
    }
    let next = if body.trim().is_empty() {
        format!("{block}\n")
    } else {
        format!("{}\n\n{}\n", body.trim_end(), block)
    };
    // best-effort (see `prepare`): the block is re-derived and re-appended on
    // the next prepare, so a failed write costs one drawer session's feature.
    let _ = std::fs::write(path, next);
}

/// Remove a `begin..end`-delimited managed block from `path` (no-op if absent).
fn remove_managed_block(path: &Path, begin: &str, end: &str) {
    let Ok(body) = std::fs::read_to_string(path) else {
        return;
    };
    let Some((start, _)) = find_marker_line(&body, begin) else {
        return;
    };
    // The end marker must follow the begin marker; an earlier stray copy would
    // otherwise splice out the wrong range.
    let Some((_, end)) = find_marker_line(&body[start..], end)
        .map(|(line_start, line_end)| (line_start + start, line_end + start))
    else {
        return;
    };
    let next = splice_out(&body, start, end);
    // best-effort (see `prepare`): the managed block simply stays until the
    // next prepare retries the removal.
    let _ = std::fs::write(path, next);
}

/// Find a marker at the start of a comment line and return the full line's
/// byte range, including its line ending when present.
fn find_marker_line(body: &str, marker: &str) -> Option<(usize, usize)> {
    let mut offset = 0;
    for line in body.split_inclusive('\n') {
        let content = line.trim_end_matches(['\r', '\n']);
        if content.starts_with(marker) {
            return Some((offset, offset + line.len()));
        }
        offset += line.len();
    }
    None
}

/// Write `name` into `dir` only if it does not already exist.
fn seed_once(dir: &Path, name: &str, contents: &str) {
    let path = dir.join(name);
    if !path.exists() {
        // best-effort (see `prepare`): an unseeded file means yazi falls back to
        // its own built-in default for it.
        let _ = std::fs::write(path, contents);
    }
}

/// Add or remove thegn's managed image-preview policy in `yazi.toml`.
/// Existing users may already have a private config seeded before the safe block
/// existed; append the block only when there is no `[plugin]` table to collide
/// with. Containment still protects user-customized configs we cannot rewrite.
fn apply_image_preview_policy(dir: &Path, enabled: bool) {
    let path = dir.join("yazi.toml");
    let Ok(body) = std::fs::read_to_string(&path) else {
        return;
    };
    let next = if enabled {
        remove_managed_image_policy(&body)
    } else if find_marker_line(&body, IMAGE_POLICY_BEGIN).is_some()
        || body.lines().any(|l| l.trim() == "[plugin]")
    {
        body.clone()
    } else {
        format!("{}\n\n{}\n", body.trim_end(), IMAGE_POLICY_BLOCK)
    };
    if next != body {
        // best-effort (see `prepare`): the policy block is recomputed from the
        // file's current contents each prepare, so a failed write self-heals.
        let _ = std::fs::write(path, next);
    }
}

fn remove_managed_image_policy(body: &str) -> String {
    let Some((start, _)) = find_marker_line(body, IMAGE_POLICY_BEGIN) else {
        return body.to_string();
    };
    let Some((_, end)) = find_marker_line(&body[start..], IMAGE_POLICY_END)
        .map(|(line_start, line_end)| (line_start + start, line_end + start))
    else {
        return body.to_string();
    };
    let next = splice_out(body, start, end);
    if next.is_empty() {
        "\n".to_string()
    } else {
        next
    }
}

/// `body` with `start..end` (a managed block) cut out. The text either side is
/// kept on separate lines — a blank line between them — so the line before the
/// block never absorbs the line after it (which would comment out a following
/// TOML table header or Lua statement). Empty when nothing else remains;
/// otherwise newline-terminated.
fn splice_out(body: &str, start: usize, end: usize) -> String {
    let before = body[..start].trim_end();
    let after = body[end..].trim_start_matches(['\r', '\n']);
    let next = match (before.is_empty(), after.is_empty()) {
        (true, true) => return String::new(),
        (true, false) => after.to_string(),
        (false, true) => before.to_string(),
        (false, false) => format!("{before}\n\n{after}"),
    };
    if next.ends_with('\n') {
        next
    } else {
        format!("{next}\n")
    }
}

/// Regenerate `theme.toml` from the accent (an `#rrggbb`). Always overwritten —
/// it is derived state, not user config.
pub fn write_theme(dir: &Path, accent_hex: &str) {
    let theme = THEME_TMPL.replace("{{ACCENT}}", accent_hex);
    // best-effort (see `Yazi::prepare`): derived state, rewritten on every
    // prepare and on every accent change — a failure costs only the accent
    // match for this session.
    let _ = std::fs::write(dir.join("theme.toml"), theme);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn cfg_with(command: &str, config_home: &str) -> Config {
        let mut c = Config::default();
        c.drawer.command = command.into();
        c.drawer.config_home = config_home.into();
        c
    }

    #[test]
    fn drawer_editor_plugin_versions_payloads_and_escapes_literal_percent() {
        let plugin = DRAWER_PLUGINS
            .iter()
            .find(|(name, _)| *name == "tg-drawer-editor.yazi")
            .map(|(_, source)| *source)
            .expect("drawer editor plugin is bundled");
        assert!(plugin.contains("editor;v1;"));
        assert!(plugin.contains("[^%w%-%._~/]"));
        assert!(plugin.contains("string.format(\"%%%02X\", c:byte())"));
    }

    fn tmpdir() -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "tg-yazi-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn resolve_bin_precedence() {
        // Configured command wins.
        assert_eq!(resolve_bin("ranger", Some("/x/yazi".into())), "ranger");
        assert_eq!(resolve_bin("  nnn  ", None), "nnn"); // trimmed
        // Else the pinned binary.
        assert_eq!(
            resolve_bin("", Some("/nix/store/x/bin/yazi".into())),
            "/nix/store/x/bin/yazi"
        );
        assert_eq!(resolve_bin("   ", Some("/x/yazi".into())), "/x/yazi");
        // Else bare `yazi`.
        assert_eq!(resolve_bin("", None), "yazi");
    }

    #[test]
    fn bin_resolves_from_config() {
        // The public wrapper threads `[drawer] command` through resolve_bin.
        assert_eq!(bin(&cfg_with("ranger", "")), "ranger");
    }

    #[test]
    fn config_home_default_is_private_under_thegn_dir() {
        let home = config_home(&cfg_with("", "")).unwrap();
        assert_eq!(home, util::thegn_dir().join("yazi"));
    }

    #[test]
    fn config_home_system_opts_out() {
        assert!(config_home(&cfg_with("", "system")).is_none());
        assert!(config_home(&cfg_with("", "none")).is_none());
        assert!(config_home(&cfg_with("", "SYSTEM")).is_none()); // case-insensitive
    }

    #[test]
    fn config_home_explicit_is_tilde_expanded() {
        let h = config_home(&cfg_with("", "/tmp/custom-yazi")).unwrap();
        assert_eq!(h, PathBuf::from("/tmp/custom-yazi"));
        let tilde = config_home(&cfg_with("", "~/cfg")).unwrap();
        assert_eq!(tilde, PathBuf::from(util::expand_tilde("~/cfg")));
    }

    #[test]
    fn prepare_seeds_and_themes() {
        let dir = tmpdir();
        let mut cfg = cfg_with("", dir.to_str().unwrap());
        cfg.theme.accent = "#abcdef".into();

        let got = Yazi::from_cfg(&cfg).prepare().unwrap();
        assert_eq!(got, dir);
        for f in ["yazi.toml", "keymap.toml", "theme.toml"] {
            assert!(dir.join(f).exists(), "{f} seeded");
        }
        // theme is rendered from the accent (placeholder substituted).
        let theme = std::fs::read_to_string(dir.join("theme.toml")).unwrap();
        assert!(theme.contains("#abcdef"));
        assert!(!theme.contains("{{ACCENT}}"));
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_prepare_seeds_tree_and_reports_env() {
        let dir = tmpdir();
        let cfg = cfg_with("", dir.to_str().unwrap());
        let fm = Yazi::from_cfg(&cfg);
        // prepare seeds the managed tree.
        assert_eq!(fm.prepare().as_deref(), Some(dir.as_path()));
        assert!(dir.join("yazi.toml").exists());
        assert!(
            dir.join("plugins")
                .join("tg-drawer-close.yazi")
                .join("main.lua")
                .exists()
        );
        // The spawn spec points YAZI_CONFIG_HOME at the private dir, argv = bin.
        let spawn = fm.spawn_spec(Path::new("/tmp/wt"));
        assert_eq!(spawn.argv, vec![bin(&cfg)]);
        assert!(
            spawn
                .env
                .iter()
                .any(|(k, v)| k == "YAZI_CONFIG_HOME" && v == &dir.to_string_lossy())
        );
        // Full caps for the isolated default.
        let caps = fm.caps();
        assert!(caps.config_isolation && caps.themed && caps.control_channel);
        assert!(caps.git_status && caps.image_policy);
        // The control channel decodes the OSC grammar.
        assert_eq!(fm.control(b"\x1b]5379;close\x07"), Some(DrawerCmd::Close));
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn system_config_home_disables_every_cap() {
        let cfg = cfg_with("", "system");
        let fm = Yazi::from_cfg(&cfg);
        assert_eq!(fm.caps(), FileManagerCaps::default());
        assert!(
            fm.prepare().is_none(),
            "no seeding for a system config-home"
        );
        assert!(fm.spawn_spec(Path::new("/tmp/wt")).env.is_empty());
    }

    #[test]
    fn provider_probe_reports_kind_binary_and_config_mode() {
        let dir = tmpdir();
        let cfg = cfg_with("", dir.to_str().unwrap());
        let report = Yazi::from_cfg(&cfg).probe();
        assert_eq!(report.seam, "files");
        assert_eq!(report.id, "yazi");
        assert!(report.notes.iter().any(|n| n.contains("config-home")));
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_seeds_drawer_control_plugins_and_keymap() {
        let dir = tmpdir();
        let cfg = cfg_with("", dir.to_str().unwrap());
        Yazi::from_cfg(&cfg).prepare().unwrap();

        // Both control plugins are vendored under plugins/.
        for name in ["tg-drawer-close.yazi", "tg-drawer-editor.yazi"] {
            let lua = dir.join("plugins").join(name).join("main.lua");
            assert!(lua.exists(), "{name} seeded");
            assert!(std::fs::read_to_string(&lua).unwrap().contains("5379"));
        }
        // The seeded keymap drives the plugins, not any removed subcommand.
        let keymap = std::fs::read_to_string(dir.join("keymap.toml")).unwrap();
        assert!(keymap.contains("plugin tg-drawer-close"));
        assert!(keymap.contains("plugin tg-drawer-editor"));
        assert!(!keymap.contains("thegn files"));
        assert!(!keymap.contains("thegn tool"));
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_migrates_stale_keymap_with_dead_commands() {
        let dir = tmpdir();
        let cfg = cfg_with("", dir.to_str().unwrap());
        // Simulate a config seeded by an older build (dead `thegn …` shell).
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("keymap.toml"),
            "[mgr]\nprepend_keymap = [\n  { on = \"q\", run = 'shell \"thegn files --close\" --orphan' },\n]\n",
        )
        .unwrap();

        Yazi::from_cfg(&cfg).prepare().unwrap();
        let keymap = std::fs::read_to_string(dir.join("keymap.toml")).unwrap();
        assert!(!keymap.contains("thegn files"), "dead binding migrated out");
        assert!(
            keymap.contains("plugin tg-drawer-close"),
            "fresh binding seeded"
        );
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_keeps_a_custom_user_keymap() {
        let dir = tmpdir();
        let cfg = cfg_with("", dir.to_str().unwrap());
        std::fs::create_dir_all(&dir).unwrap();
        // A user keymap without our dead strings must survive untouched.
        std::fs::write(dir.join("keymap.toml"), "# my keys\n").unwrap();

        Yazi::from_cfg(&cfg).prepare().unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("keymap.toml")).unwrap(),
            "# my keys\n",
        );
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_disables_image_previews_by_default() {
        let dir = tmpdir();
        let cfg = cfg_with("", dir.to_str().unwrap());

        Yazi::from_cfg(&cfg).prepare().unwrap();
        let yazi = std::fs::read_to_string(dir.join("yazi.toml")).unwrap();
        assert!(yazi.contains(IMAGE_POLICY_BEGIN));
        assert!(yazi.contains("mime = \"image/*\", run = \"noop\""));
        assert!(yazi.contains("prepend_preloaders"));
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_image_preview_opt_in_removes_managed_block() {
        let dir = tmpdir();
        let mut cfg = cfg_with("", dir.to_str().unwrap());
        Yazi::from_cfg(&cfg).prepare().unwrap();

        cfg.drawer.image_previews = true;
        Yazi::from_cfg(&cfg).prepare().unwrap();
        let yazi = std::fs::read_to_string(dir.join("yazi.toml")).unwrap();
        assert!(!yazi.contains(IMAGE_POLICY_BEGIN));
        assert!(!yazi.contains(IMAGE_POLICY_END));
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_seeds_git_status_by_default() {
        let dir = tmpdir();
        let cfg = cfg_with("", dir.to_str().unwrap());
        Yazi::from_cfg(&cfg).prepare().unwrap();

        // Plugin vendored under plugins/git.yazi/main.lua.
        let plugin = dir.join("plugins").join("git.yazi").join("main.lua");
        assert!(plugin.exists(), "git.yazi plugin seeded");
        let lua = std::fs::read_to_string(&plugin).unwrap();
        assert!(lua.contains("return { setup = setup, fetch = fetch }"));

        // Fetchers registered in yazi.toml; setup wired in init.lua.
        let yazi = std::fs::read_to_string(dir.join("yazi.toml")).unwrap();
        assert!(yazi.contains(GIT_POLICY_BEGIN));
        assert!(yazi.contains("[[plugin.prepend_fetchers]]"));
        assert!(yazi.contains("run = \"git\""));
        let init = std::fs::read_to_string(dir.join("init.lua")).unwrap();
        assert!(init.contains("require(\"git\"):setup"));
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_status_block_is_idempotent_and_keeps_one_plugin_table() {
        let dir = tmpdir();
        let cfg = cfg_with("", dir.to_str().unwrap());
        Yazi::from_cfg(&cfg).prepare().unwrap();
        Yazi::from_cfg(&cfg).prepare().unwrap(); // second pass must not duplicate

        let yazi = std::fs::read_to_string(dir.join("yazi.toml")).unwrap();
        assert_eq!(
            yazi.matches(GIT_POLICY_BEGIN).count(),
            1,
            "no duplicate block"
        );
        // Image policy owns the only literal `[plugin]` table; git uses
        // array-of-tables, so the config stays valid TOML.
        assert_eq!(yazi.matches("\n[plugin]\n").count(), 1);
        let init = std::fs::read_to_string(dir.join("init.lua")).unwrap();
        assert_eq!(init.matches(GIT_INIT_BEGIN).count(), 1);
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn generated_yazi_toml_stays_valid_with_image_and_git_blocks() {
        // The git fetchers use array-of-tables so they extend the image policy's
        // `[plugin]` table instead of duplicating it. A regression here would
        // make yazi silently fall back to presets, so assert the file parses.
        let dir = tmpdir();
        let cfg = cfg_with("", dir.to_str().unwrap());
        Yazi::from_cfg(&cfg).prepare().unwrap();
        let body = std::fs::read_to_string(dir.join("yazi.toml")).unwrap();
        let parsed: toml::Value = toml::from_str(&body).expect("generated yazi.toml is valid TOML");
        let fetchers = parsed["plugin"]["prepend_fetchers"]
            .as_array()
            .expect("prepend_fetchers array");
        assert_eq!(fetchers.len(), 2, "two git fetchers registered");
        // Image policy keys remain on the same table.
        assert!(parsed["plugin"].get("prepend_previewers").is_some());
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_status_opt_out_removes_managed_blocks() {
        let dir = tmpdir();
        let mut cfg = cfg_with("", dir.to_str().unwrap());
        Yazi::from_cfg(&cfg).prepare().unwrap();

        cfg.drawer.git_status = false;
        Yazi::from_cfg(&cfg).prepare().unwrap();
        let yazi = std::fs::read_to_string(dir.join("yazi.toml")).unwrap();
        assert!(!yazi.contains(GIT_POLICY_BEGIN));
        assert!(!yazi.contains(GIT_POLICY_END));
        assert!(!yazi.contains("[[plugin.prepend_fetchers]]"));
        // The image policy block survives the git-block removal.
        assert!(yazi.contains(IMAGE_POLICY_BEGIN));
        let init = std::fs::read_to_string(dir.join("init.lua")).unwrap();
        assert!(!init.contains(GIT_INIT_BEGIN));
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_adds_policy_to_old_default_without_plugin_table() {
        let dir = tmpdir();
        let cfg = cfg_with("", dir.to_str().unwrap());
        std::fs::write(
            dir.join("yazi.toml"),
            "[mgr]\nratio = [1, 3, 4]\n\n[preview]\ntab_size = 2\n",
        )
        .unwrap();

        Yazi::from_cfg(&cfg).prepare().unwrap();
        let yazi = std::fs::read_to_string(dir.join("yazi.toml")).unwrap();
        assert!(yazi.contains(IMAGE_POLICY_BEGIN));
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_does_not_append_policy_to_user_plugin_table() {
        let dir = tmpdir();
        let cfg = cfg_with("", dir.to_str().unwrap());
        std::fs::write(dir.join("yazi.toml"), "[plugin]\nprepend_previewers = []\n").unwrap();

        Yazi::from_cfg(&cfg).prepare().unwrap();
        let yazi = std::fs::read_to_string(dir.join("yazi.toml")).unwrap();
        assert!(!yazi.contains(IMAGE_POLICY_BEGIN));
        assert_eq!(yazi.matches("[plugin]").count(), 1);
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn prepare_preserves_user_edits_while_applying_policy_and_regenerates_theme() {
        let dir = tmpdir();
        let cfg = cfg_with("", dir.to_str().unwrap());
        Yazi::from_cfg(&cfg).prepare().unwrap();

        // User edits yazi.toml/keymap.toml; stale theme placeholder left behind.
        std::fs::write(dir.join("yazi.toml"), "# my edits\n").unwrap();
        std::fs::write(dir.join("keymap.toml"), "# my keys\n").unwrap();
        std::fs::write(dir.join("theme.toml"), "stale {{ACCENT}}\n").unwrap();

        Yazi::from_cfg(&cfg).prepare().unwrap();
        let yazi = std::fs::read_to_string(dir.join("yazi.toml")).unwrap();
        assert!(
            yazi.starts_with("# my edits\n"),
            "yazi.toml edits preserved"
        );
        assert!(yazi.contains(IMAGE_POLICY_BEGIN), "safe policy appended");
        assert_eq!(
            std::fs::read_to_string(dir.join("keymap.toml")).unwrap(),
            "# my keys\n",
            "keymap.toml preserved"
        );
        let theme = std::fs::read_to_string(dir.join("theme.toml")).unwrap();
        assert!(!theme.contains("{{ACCENT}}"), "theme.toml regenerated");
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn image_preview_opt_in_keeps_neighbouring_lines_apart() {
        // The bundled yazi.toml has user-visible config right after the managed
        // image block; removing the block must not glue `tab_size = 2` onto the
        // next line (here a table header, which would then vanish into the
        // previous line and break the TOML).
        let dir = tmpdir();
        let mut cfg = cfg_with("", dir.to_str().unwrap());
        cfg.drawer.git_status = false;
        let body = format!(
            "[preview]\ntab_size = 2\n\n{IMAGE_POLICY_BLOCK}\n\n[[opener.edit]]\nrun = 'x'\n"
        );
        std::fs::write(dir.join("yazi.toml"), body).unwrap();

        cfg.drawer.image_previews = true;
        Yazi::from_cfg(&cfg).prepare().unwrap();
        let yazi = std::fs::read_to_string(dir.join("yazi.toml")).unwrap();
        assert!(!yazi.contains(IMAGE_POLICY_BEGIN));
        assert!(yazi.contains("tab_size = 2\n"), "{yazi}");
        let parsed: toml::Value = toml::from_str(&yazi).expect("still valid TOML");
        assert_eq!(parsed["preview"]["tab_size"].as_integer(), Some(2));
        assert!(parsed["opener"]["edit"].is_array(), "{yazi}");
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_status_opt_out_keeps_user_lines_after_the_block() {
        // A user line after the managed init block must not be appended onto a
        // preceding Lua comment (which would silently comment it out).
        let dir = tmpdir();
        let mut cfg = cfg_with("", dir.to_str().unwrap());
        Yazi::from_cfg(&cfg).prepare().unwrap();
        let init = dir.join("init.lua");
        let seeded = std::fs::read_to_string(&init).unwrap();
        std::fs::write(
            &init,
            format!(
                "-- my plugins\n\n{}\n\nrequire(\"mine\"):setup()\n",
                seeded.trim_end()
            ),
        )
        .unwrap();

        cfg.drawer.git_status = false;
        Yazi::from_cfg(&cfg).prepare().unwrap();
        let body = std::fs::read_to_string(&init).unwrap();
        assert!(!body.contains(GIT_INIT_BEGIN));
        assert!(
            body.lines().any(|l| l == "require(\"mine\"):setup()"),
            "user statement kept on its own line: {body:?}"
        );
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_status_opt_out_removes_annotated_closing_marker_line() {
        let dir = tmpdir();
        let mut cfg = cfg_with("", dir.to_str().unwrap());
        let init = dir.join("init.lua");
        std::fs::write(
            &init,
            format!(
                concat!(
                    "-- user's plugins\n{GIT_INIT_BEGIN}\n",
                    "require(\"git\"):setup {{ order = 1500 }}\n",
                    "{GIT_INIT_END} (generated)\nrequire(\"mine\"):setup()\n",
                ),
                GIT_INIT_BEGIN = GIT_INIT_BEGIN,
                GIT_INIT_END = GIT_INIT_END,
            ),
        )
        .unwrap();

        cfg.drawer.git_status = false;
        Yazi::from_cfg(&cfg).prepare().unwrap();

        let body = std::fs::read_to_string(&init).unwrap();
        assert!(
            body.lines().any(|line| line == "-- user's plugins"),
            "{body:?}"
        );
        assert!(
            body.lines().any(|line| line == "require(\"mine\"):setup()"),
            "{body:?}"
        );
        assert!(!body.contains("(generated)"), "{body:?}");
        assert!(!body.contains("require(\"git\"):setup"), "{body:?}");
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_preserves_non_utf8_init_lua_when_adding_git_status() {
        let dir = tmpdir();
        let cfg = cfg_with("", dir.to_str().unwrap());
        let init = dir.join("init.lua");
        let original: &[u8] = b"-- user's plugin config with invalid byte: \xff\n";
        std::fs::write(&init, original).unwrap();

        Yazi::from_cfg(&cfg).prepare().unwrap();

        assert_eq!(std::fs::read(&init).unwrap().as_slice(), original);
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_managed_block_ignores_an_end_marker_before_begin() {
        let dir = tmpdir();
        let path = dir.join("init.lua");
        let body = format!("-- see {GIT_INIT_END}\nlocal a = 1\n{GIT_INIT_BLOCK}\nlocal b = 2\n");
        std::fs::write(&path, body).unwrap();
        remove_managed_block(&path, GIT_INIT_BEGIN, GIT_INIT_END);
        let next = std::fs::read_to_string(&path).unwrap();
        assert!(!next.contains(GIT_INIT_BEGIN), "{next}");
        assert_eq!(next.matches("local a = 1").count(), 1, "{next}");
        assert!(next.contains("local b = 2"), "{next}");
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_system_writes_nothing() {
        let cfg = cfg_with("", "system");
        assert!(Yazi::from_cfg(&cfg).prepare().is_none());
    }

    #[test]
    fn write_theme_substitutes_every_accent() {
        let dir = tmpdir();
        write_theme(&dir, "#123456");
        let theme = std::fs::read_to_string(dir.join("theme.toml")).unwrap();
        assert!(!theme.contains("{{ACCENT}}"));
        assert!(theme.matches("#123456").count() >= 2); // appears on multiple surfaces
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }
}

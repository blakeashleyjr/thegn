# Design — batteries-included platform distributions

## Current support matrix

| Platform path      | Current state            | Bundle contract                                                                                                                                                                                                                                                                                                                                                                |
| ------------------ | ------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Nix Linux/macOS    | Shipped baseline         | Thegn + pinned Alacritty + Fira Code Nerd Font + generated Fontconfig and writable Alacritty config                                                                                                                                                                                                                                                                            |
| Standalone Linux   | Implemented; unrehearsed | `install.sh --batteries` reuses host Alacritty or builds pinned Alacritty user-locally, verifies and installs the pinned font user-locally, and copies the config only when absent; host dependencies remain delegated; `test/clean-batteries-vm.sh` covers signed release inputs and previous-tag upgrade, but clean-host rehearsal remains open until its output is recorded |
| macOS app/launcher | Partial                  | Opt-in batteries assembly bundles Alacritty, Fira Code Nerd Font, generated config, and a verified enabled Darwin Thegn binary plus authenticated release identity; clean-host rehearsal remains                                                                                                                                                                               |
| Windows            | Deferred                 | No batteries components are bundled; host terminal/font/config and source-built binary remain delegated; use a supported x86_64 Linux host; implementation is tracked by THE-140/THE-145                                                                                                                                                                                       |

The published matrix in the README names what is bundled, generated
user-locally, and delegated to the host. A path is not supported merely because
a build script can render an artifact.

## Nix reference implementation

`nix/batteries.nix` is the normative baseline: inputs are pinned by the flake;
Fontconfig points at the packaged Nerd Font; an immutable Alacritty template is
copied to writable per-user state; and the wrapper passes that exact config to
the terminal before launching Thegn. It avoids installing fonts or modifying an
existing terminal globally.

## Remaining platform decisions

Standalone Linux implements the explicit `--batteries` installer mode, with
fixture coverage for its opt-in boundary and user-local terminal/font/config
ownership. Its `--verified-binary` input installs a caller-verified release
archive executable without building Thegn from source. The clean-VM script
checks both release generations against their attested manifests, both Linux
launchers, previous-tag upgrades, and preservation of pre-existing
terminal/font configuration; its clean-host rehearsal remains open until a
release VM run is attached to the release record. macOS batteries assembly
composes the launcher/app tooling with the terminal and font. It stages the
requested enabled Darwin executable and release identity through the shared
verifier before promotion. The verifier obtains the signed manifest attestation
and workflow run from GitHub CLI, checks the current annotated tag through Git,
and binds both to the pinned repository and source commit from the checkout.
The app carries source, target, archive, binary, and release run identity
metadata. Refused inputs leave an existing app untouched. Clean-host rehearsal
remains required before calling the path verified.
Windows batteries support is explicitly deferred to THE-140/THE-145, with a
supported x86_64 Linux host as the documented fallback.

The Nix batteries wrapper exports its immutable Alacritty and font-package
paths so `thegn doctor` can inspect the actual bundled runtime on macOS as well
as Linux. Standalone Linux continues to use its installer marker and host
discovery path.

## Verification and supply chain

Every claimed artifact needs a clean-host/VM rehearsal covering install,
launch, writable config, terminal identity/capabilities, font availability,
doctor output, upgrade, and uninstall/recovery as applicable. Exact commands
and artifact identity are persisted in release documentation. Artifacts must
derive from THE-52's checksummed and attested release inputs rather than an
untracked binary copy.

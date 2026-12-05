# NixOS module config parity design

## Intent

Make the declarative `services.rustyconnect` configuration on NixOS match the
configuration model the app actually reads, so users can select a backend and
set the relevant behaviour without hand-editing `~/.config/rustyconnect/config.json`.

This is the first Linux/NixOS improvement. The privileged helper, its polkit
policy, and the non-NixOS install scripts are out of scope.

## Goals

- Expose all existing app settings that make sense system-wide.
- Provision a complete `/etc/rustyconnect/config.json` for the NixOS fallback path.
- Package `gpclient` with the NixOS module when the gpclient backend is selected.
- Keep secrets out of Nix configuration and the generated JSON.

## Non-goals

- Replacing the sudo wrapper / `NOPASSWD` model with the root helper.
- Installing or configuring the non-NixOS helper from Nix.
- Making per-user theme selection declarative.

## Anti-goals

- A generated config that silently drops a configured field.
- Passing passwords in argv or writing them to Nix store/config files.

## Constraints

- `AppConfig` in `rustyconnect-core/src/config.rs` is the source of truth for JSON
  field names and enum spellings (`Password`, `Saml`, `Openconnect`, `Gpclient`,
  `System`, `Dark`, `Light`).
- The NixOS module currently generates `auth` correctly but omits `backend`,
  `reuse_credentials`, `gpclient_bin`, `connect_at_startup`, `close_to_tray`,
  and `theme`.
- `gpclient` is available in the current nixpkgs as `pkgs.gpclient` (2.6.5);
  the old `globalprotect-openconnect` alias has been removed.
- Adding new defaulted module options is backwards compatible for existing
  NixOS configurations.

## Approaches

1. **Extend the current module in place (chosen).** Add typed options for the
   missing fields, generate a complete config, and install `pkgs.gpclient` when
   needed. Small diff, preserves the existing sudo model, and directly fixes
   the drift.
2. **Unify NixOS onto the root helper now.** Replace sudo wrappers with the
   polkit helper. This gives one privilege model across Linux installs, but
   changes security-sensitive runtime behavior and is too large for this first
   step.
3. **Write a generic config generator from a NixOS attr set.** More flexible,
   but duplicates the Rust schema in Nix code and adds complexity without a
   second consumer today.

## Decisions

- Add `services.rustyconnect.backend`: `"openconnect"` (default) or `"gpclient"`.
  It sets every provisioned portal's `backend` and controls whether
  `pkgs.gpclient` is installed.
- Add `services.rustyconnect.reuseCredentials` (bool, default `true`) and write it
  to each portal as `reuse_credentials`.
- Add `services.rustyconnect.connectAtStartup` and `closeToTray` (bools, default
  `false`) and write them under `settings`.
- Add an optional per-portal `backend` override. Portal-level values win over
  the service-level `backend`, so mixed setups are possible.
- Keep `theme` out of the module: it is a per-user preference already
  configurable in the GUI. The generated JSON will include the default
  `"System"` value via Rust's `#[serde(default)]`.
- Set `gpclient_bin` in generated settings to `${pkgs.gpclient}/bin/gpclient`
  when gpclient is enabled; otherwise leave it empty.
- `last_portal` remains `null` in the system config. `connectAtStartup` is
  therefore a user-config-only feature for now: the declarative fallback has no
  way to know which portal should be selected. The module option is still
  written so user configs can be generated consistently; the GUI behavior is
  unchanged.
- nixpkgs' `gpclient` invokes `gpauth`/`gpservice` and expects the upstream
  privilege flow. The module will install the package and set its path, but it
  will not add sudo/polkit rules for gpclient in this change. Running gpclient
  from RustyConnect on NixOS remains unverified and may require a separate helper
  integration; this design does not claim to fix gpclient root access.
- Keep the existing `openconnectPackage`, `allowedUsers`, and sudo wrapper
  behavior unchanged.
- Update `flake.nix` check configuration to exercise the gpclient branch and
  the new options.
- Update README NixOS example with the new options.

## What is left to the builder

- Implement the module changes in `module.nix`.
- Update the NixOS module evaluation check in `flake.nix`.
- Update the README example.
- Run `nix flake check`, plus `nix develop -c cargo test` if available.

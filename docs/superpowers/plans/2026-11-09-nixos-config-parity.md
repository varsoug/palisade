# NixOS Config Parity Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Expand `services.rustyconnect` so NixOS can declaratively select the tunnel backend and set the app settings that belong in `/etc/rustyconnect/config.json`.

**Architecture:** The NixOS module remains the generator of the fallback config. New options are added to `module.nix`; the generated JSON is validated with a small Nix assertion test and `nix flake check`. The privilege model stays unchanged: openconnect continues through the sudo wrapper, and gpclient is only installed/path-wired, with its root flow explicitly unverified.

**Tech Stack:** NixOS modules, nixpkgs lib types, JSON generation, flake checks, Markdown documentation.

**Spec:** `docs/superpowers/specs/2026-11-09-nixos-config-parity-design.md`

## Global Constraints

- No secrets in Nix configuration or `/etc/rustyconnect/config.json`.
- JSON field names and enum spellings must match `rustyconnect-core/src/config.rs`: `auth` is `"Password"`/`"Saml"`, `backend` is `"Openconnect"`/`"Gpclient"`, `theme` is `"System"`.
- Existing `openconnectPackage`, `allowedUsers`, and sudo wrapper behavior must not change.
- `last_portal` remains `null`; `connectAtStartup` is written but does not auto-select a portal from the system config.
- Nix flake only sees git-tracked files; `git add` new Nix files before any `nix build`.
- Keep `nix flake check` and Rust tests/clippy green.

## Review Focus

- A user enables the gpclient backend: the package is installed and `gpclient_bin` points to `${pkgs.gpclient}/bin/gpclient`. Covered by module eval assertions.
- A portal sets `backend` explicitly while the service uses the other backend: the portal value wins. Covered by module eval assertions.
- `reuseCredentials = false` reaches each generated portal as `reuse_credentials = false`. Covered by module eval assertions.
- `connectAtStartup = true` and `closeToTray = true` reach generated settings. Covered by module eval assertions.
- Existing configurations without new options continue to evaluate with defaults. Covered by the default flake check config and the full `nix flake check`.

---

### Task 1: Expand the NixOS module options and generated config

**Files:**
- Modify: `module.nix`
- Test: `flake.nix` module-eval check (extended in Task 2)

**Interfaces:**
- Consumes: `services.rustyconnect.portals`, `services.rustyconnect.allowedUsers`, `services.rustyconnect.openconnectPackage` from the existing module.
- Produces:
  - `services.rustyconnect.backend` — enum `"openconnect" | "gpclient"`, default `"openconnect"`.
  - `services.rustyconnect.reuseCredentials` — bool, default `true`.
  - `services.rustyconnect.connectAtStartup` — bool, default `false`.
  - `services.rustyconnect.closeToTray` — bool, default `false`.
  - Per-portal `backend` — same enum, default from service-level `backend`.
  - Generated `/etc/rustyconnect/config.json` containing all fields above plus `gpclient_bin`.

- [ ] **Step 1: Add new option declarations**

In `module.nix`, inside `options.services.rustyconnect`, add `backend`, `reuseCredentials`, `connectAtStartup`, and `closeToTray` with the defaults from Interfaces. In the `portalType` submodule, add a `backend` option whose default is the enclosing service-level `backend` value (use `config.services.rustyconnect.backend`, not a hard-coded string). Use clear descriptions matching the Rust config meanings.

- [ ] **Step 2: Generate the complete app config**

In `module.nix`, change `appConfig` so each portal writes:
- `name`, `portal`, `username` as before;
- `auth` mapped as before;
- `backend` mapped from the portal's effective backend to `"Openconnect"` or `"Gpclient"`;
- `reuse_credentials` from `cfg.reuseCredentials`.

Change `settings` to include:
- `reconnect_on_drop = true`;
- `autostart = false`;
- `connect_at_startup = cfg.connectAtStartup`;
- `openconnect_bin = openconnectBin`;
- `gpclient_bin = if cfg.backend == "gpclient" || any portal backend is gpclient then "${cfg.gpclientPackage}/bin/gpclient" else ""`;
- `close_to_tray = cfg.closeToTray`.

Add a `gpclientPackage` package option defaulting to `pkgs.gpclient`. Do not add sudoers or polkit rules for gpclient.

- [ ] **Step 3: Install gpclient when selected**

In `config = lib.mkIf cfg.enable`, add `lib.optional (cfg.backend == "gpclient" || any portal backend is gpclient) cfg.gpclientPackage` to `environment.systemPackages`, keeping the existing `sudoWrapper` optional entry.

- [ ] **Step 4: Evaluate the module default branch**

Run: `nix flake check`
Expected: PASS including the existing `module-eval` check.

- [ ] **Step 5: Commit**

```bash
git add module.nix
git commit -m "feat(nixos): expand rustyconnect module config options"
```

---

### Task 2: Extend flake checks to cover the new configuration

**Files:**
- Modify: `flake.nix`
- Uses: options from Task 1

**Interfaces:**
- Consumes: `services.rustyconnect.backend`, `reuseCredentials`, `connectAtStartup`, `closeToTray`, and per-portal `backend`.
- Produces: a `module-eval` check that verifies generated `/etc/rustyconnect/config.json` JSON fields.

- [ ] **Step 1: Add eval assertions for generated config**

In the existing eval-only `nixosSystem` check in `flake.nix`, add an `assertions` list. Keep the original configuration (default backend, one SAML portal) and add assertions that:
- `builtins.fromJSON (builtins.readFile path)` parses the generated config;
- `config.environment.etc."rustyconnect/config.json".text` equals generated JSON;
- default portal has `backend == "Openconnect"` and `reuse_credentials == true`;
- default settings have `"Openconnect"` binary with the sudo wrapper and empty `gpclient_bin`.

- [ ] **Step 2: Add a second eval check for gpclient and overrides**

Add a second eval-only `nixosSystem` in `flake.nix` (or a helper function used twice) with:
- `services.rustyconnect.backend = "gpclient"`;
- `reuseCredentials = false`, `connectAtStartup = true`, `closeToTray = true`;
- two portals: one without a portal-level backend, one with `backend = "openconnect"`.
Assert that the first portal has `backend == "Gpclient"`, the second has `"Openconnect"`; both have `reuse_credentials == false`; settings have `connect_at_startup = true`, `close_to_tray = true`, and a non-empty `gpclient_bin`.

- [ ] **Step 3: Run flake check**

Run: `nix flake check`
Expected: PASS; the new assertions are evaluated but the toplevel is not built.

- [ ] **Step 4: Commit**

```bash
git add flake.nix
git commit -m "test(nixos): check rustyconnect declarative config fields"
```

---

### Task 3: Document the NixOS options and verify the whole change

**Files:**
- Modify: `README.md`
- Uses: options from Task 1

**Interfaces:**
- Consumes: public option names from Task 1.
- Produces: an updated README example users can copy.

- [ ] **Step 1: Update the NixOS example**

In `README.md`, update the `services.rustyconnect` example to show `backend`, `reuseCredentials`, `connectAtStartup`, `closeToTray`, and a portal-level `backend` override. Mention that `gpclient` is installed automatically when selected and that its root privileges are not configured by this module.

- [ ] **Step 2: Run project verification**

Run: `nix flake check`
Expected: PASS.

Run: `nix develop -c cargo clippy --all-targets -- -D warnings`
Expected: PASS; reports if `nix develop` is unavailable.

Run: `nix develop -c cargo test`
Expected: PASS; reports if `nix develop` is unavailable.

- [ ] **Step 3: Review working tree and commit**

Run: `git status --short`
Expected: only intended modified files plus the design doc and plan.

```bash
git add README.md
git commit -m "docs: document new rustyconnect NixOS options"
```

## Final Verification

- `nix flake check` passes from the repository root.
- Generated `/etc/rustyconnect/config.json` includes backend, reuse, binary paths, and the selected app settings in both default and gpclient eval cases.
- README documents the new options and the gpclient privilege caveat.
- No passwords or secrets are introduced into Nix config or generated JSON.

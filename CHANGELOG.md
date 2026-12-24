# Changelog

All notable changes to SEED Sync. Format follows [Keep a Changelog](https://keepachangelog.com).
Pre-1.0; prereleases are tagged `v<version>-test<N>`.

## [Unreleased]

## [0.10.1] - 2026-12-23

### Fixed
- **Every outgoing metadata sync was reported as failed since 0.10.0.** After the move to iroh
  1.7, the last step of a sync, waiting for the other device to finish, returned an error even
  though the data had been exchanged and stored. The log filled with `sync failed ... Failed to
  close connection`, and a device stopped telling its other peers that new entries had arrived,
  which slows how changes spread across several devices. Fixed in the patched `iroh-docs`.

## [0.10.0] - 2026-12-23

### Added
- **Post-quantum key exchange between devices.** Connections between two devices on this version
  or later agree their keys with a hybrid of X25519 and ML-KEM, so traffic recorded today stays
  private against a future quantum computer. A connection to a device on an older version falls
  back to X25519 alone. Device identity is still Ed25519.

### Changed
- **iroh 1.0.3 to 1.7.0, from crates.io.** SEED Sync carried its own patched copy of iroh for the
  runaway-memory bug ([iroh#4390](https://github.com/n0-computer/iroh/issues/4390)). iroh fixed
  that in 1.4.0, so the patched copy is gone. The patched `iroh-blobs` and `iroh-docs` stay; the
  bugs they fix are still present upstream. Upgrade the devices that share a folder together:
  syncing between this version and 0.9.x or earlier was not verified.

## [0.9.2] - 2026-12-23

### Added
- **Check for updates, from the tray.** The tray menu has a new **Check for updates** entry that
  says whether a newer version is out. When one is, the entry becomes **Update to** that version
  and a click installs it; on a system-package install it names the package manager command
  instead. The app also checks by itself once a day and tells you once about each new version.
  The scheduled automatic updates are unchanged. `seed-cli check-update` and `seed-cli update` do
  the same from a terminal.

## [0.9.1] - 2026-12-23

### Fixed
- **The daily auto-update on Linux tarball installs never ran an update.** The update timer runs
  with systemd's `PATH`, which usually has no `~/.local/bin`, so `seed-sync --update` could not
  find `seed-daemon` and stopped with "not installed". Running the command from a terminal
  worked, which hid it. The script now looks in its own install directory first. Installs that
  already have the broken script need one manual `seed-sync --update` to pick this up.

## [0.9.0] - 2026-12-22

A maintenance release: no new features, a large dependency refresh, and every open security
advisory cleared.

### Changed
- **Dependencies brought up to date.** The larger moves: `ed25519-dalek` 3, `rand` 0.10,
  `rusqlite` 0.44 (and the SQLite it bundles), `uniffi` 0.33, `sysinfo` 0.40, `tray-icon` 0.26,
  `directories` 6, `iroh-mdns-address-lookup` 0.6, `qrcode` 0.15, `hickory-resolver` 0.26.4 and
  `rustls` 0.23.49, plus the usual round of minor and patch bumps. Config and data locations are
  unchanged.
- **cargo-deny is clean again**, so the release gate passes: `rustls-webpki`, `webpki-roots`,
  `webpki-root-certs`, `ctutils` and `url` moved to patched releases (RUSTSEC-2026-0381, -0382,
  -0383, -0385, -0592), and the `rusqlite` bump cleared RUSTSEC-2026-0459.
- **Android gets the rustls platform verifier from the rustls Maven repository** instead of a
  copy bundled inside the Rust crate, which newer versions of the crate no longer ship. The
  version is read from `Cargo.lock`, so the Kotlin and Rust halves cannot drift apart.
- The minimum Rust version is now 1.91 (was 1.85).
- Dependabot now opens weekly update pull requests for Cargo and GitHub Actions. It skips
  `iroh-blobs`, `iroh-gossip`, `iroh-docs` and `bao-tree`, which have to move together.

### Removed
- The unused `notify` dependency. Nothing in the workspace called it.

### Fixed
- Local-network (mDNS) discovery now replaces a peer's cached address when that peer shows up
  with a new one, from the `iroh-mdns-address-lookup` update.

## [0.8.0] - 2026-09-17

### Added
- **Release builds move to GitHub Actions.** `.github/workflows/release.yml` builds every
  platform via `.github/workflows/build.yml` and publishes one GitHub release — on the public
  `steeb-k/seed-sync-binaries` repo, exactly as the old local-build workflow did — with all eight
  assets attached in a single call, after a version gate (tag == workspace version == Android
  `versionName`/`versionCode`). A dashed tag (`v<ver>-test<N>`) publishes a prerelease every
  updater ignores, for rehearsing a pipeline change before it ships. Windows is still signed with
  Azure Trusted Signing over OIDC, Android with the release keystore, and macOS with the same
  Developer ID as Nullgate, notarized and stapled (until now the bundle was ad-hoc signed and
  relied on the `curl | sh` install to dodge Gatekeeper). See `docs/ci-release.md`.
- **Native Linux packages, with updates.** Every release now also carries a `.deb` (Debian 13+,
  Ubuntu 24.04+), an `.rpm` (Fedora 40+, openSUSE Tumbleweed), an Arch package
  (`.pkg.tar.zst`, also published to the AUR). The `.deb`/`.rpm`
  ship signed apt/dnf/zypper repository definitions so a downloaded package self-subscribes to
  future updates; Arch users add the `[kznjk]` repository by hand or build the `seed-sync` AUR
  package. The packages install under `/usr`, stage the (per-user, `systemd --user`) daemon unit
  without enabling it, and refuse to install over the tarball's `~/.local/bin` install and vice
  versa (`seed-sync --update` now detects a package-managed install and declines to touch it).
  CI installs and removes the `.deb` under a real apt, installs and removes the `.rpm` on Fedora,
  and builds the PKGBUILD in an Arch container, before any release is published. The packages also ship a system-wide tray autostart entry
  (`/etc/xdg/autostart`, a config file with the usual `Hidden=true` per-user opt-out), and the
  GUI's **Start Daemon** button now enables the per-user unit (`systemctl --user enable --now`)
  rather than starting it for the current login only.
- `seed-gui --version` prints the version, as `seed-daemon --version` does.

### Changed
- `h2` 0.4.19 and `rustls` 0.23.45 for RUSTSEC-2026-0258 and RUSTSEC-2026-0285; cargo-deny had
  been failing on `main` since 0.7.4, and the release gate runs the same check.
- **The Android release keystore is new** (generated 2026-09-17; no shipped install was ever
  signed with the old one). A device that still has an earlier release APK must uninstall it
  before installing this one; from here on every release is signed with this key, forever.

### Fixed
- **A share whose folder is on a removed drive no longer kills the daemon on every start**
  (known-issues #37). Losing a share's folder — an unplugged external drive, an unmounted
  network share — used to abort startup silently (`exit 0`), taking down every *other* share on
  the same daemon along with it, and the Windows service's failure-action restart loop never
  broke out because the daemon "succeeded" each time. The share is now held inert as
  `FolderMissing`, is never destructively recreated, and resumes on its own once the folder
  reappears; the rest of the daemon starts normally, and a startup failure that really is fatal
  now carries a real exit code to the Windows Service Control Manager instead of exit 0.
- **A member that lists a blob it cannot actually serve no longer refuses every peer's fetch of
  it forever** (known-issues #38). A metadata-only health check could credit a blob as `Healthy`
  even when its underlying data was missing or unreadable (a pre-#33 GC edge case, a moved or
  deleted `data/<hash>.data`), so the re-import repair that should have caught it never ran; the
  serving side also never recorded that it had refused a fetch, so nothing triggered a repair on
  its own. The health pass now proves servability with an actual read before crediting a blob,
  caches that per share so steady state stays cheap, and a refused fetch is now itself the
  trigger for a debounced repair pass. Getting the repair to actually take also required a hunk
  in the vendored `iroh-blobs` fork (hunk 3 — see `vendor/README.md`): a blob handle poisoned by
  a failed open or an idle store `persist()` was never reloaded, a re-import over a poisoned
  handle used to merge instead of replace (so it kept pointing at the missing owned file), and
  `observe()` on a poisoned handle could panic the store's actor thread. Covered by a new
  tier-1 red-then-green suite, `crates/seed-core/tests/serve_repair.rs`.

## [0.7.4] - 2026-09-04

### Fixed
- The daemon now provisions its own inbound firewall rule and Windows service recovery actions
  on every start (not just at install time), so a deleted rule, a moved install path, or an MSI
  whose firewall custom action misfired heals on the next service start instead of needing a
  reinstall.
- Service recovery actions need `SERVICE_START` to actually take effect; the captive-portal probe
  is quieter about routine failures.
- Repair a wedged transport in-process instead of waiting for a full daemon restart
  (known-issues #36).

### Changed
- The Android build now generates its UniFFI bindings from the release host build (not debug),
  saving several GB of `target/` on machines building both the MSI and the APK back to back.

## [0.7.3] - 2026-08-26

### Fixed
- The MSI's firewall custom action only ever installed one of its two per-profile rules (each
  profile's exception needs its own distinct `Name`, or the custom action silently replaces the
  earlier one) — both are now installed.
- A flapping share could disarm the #23 connectivity self-heal ladders, because their episode
  clocks reset on every blip instead of accumulating toward the retry rungs (known-issues #35).

## [0.7.2] - 2026-08-25

### Fixed
- The MSI now installs an inbound Windows Firewall rule for the daemon; without it, a service
  never gets the interactive firewall prompt, so inbound QUIC dials were silently dropped and a
  share leaned entirely on relay-coordinated holepunching.
- A removed or paused share kept reconciling after it was gone, instead of stopping cleanly.

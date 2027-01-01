# Changelog

All notable changes to **Nem Sim Coach** are documented in this file.

## [1.2.5] - 2027-01-01

### Visual Polish
- Updated the Nem Sim Coach application icon bundle (`AppIcon.ico`, `AppIcon.png`, `icon_256.png`, and `icon_64.rgba`) to the bold bars/arrow U1 design across the desktop app, window chrome, taskbar, and installers.

## [1.2.4] - 2026-12-30

### In-App Self-Updater & Windows Integration
- **Stationary 1-Click In-Place Updater:** Replaced the update drawer, GitHub download links, and duplicate Setup footer actions with a single fixed-width stationary top-bar Update/Install button that paints a visible `Installing...` state and updates cleanly in place, plus persistent manual-restore guidance if a rollback fails.
- **Automatic Windows Icon-Cache Refresh:** Fires Win32 `SHChangeNotify` immediately after an in-place Windows `.exe` swap so Desktop, Start Menu, and Taskbar shortcut icons refresh automatically.
- **macOS CI Packaging Fix:** Fixed the stationary update button unit test when running outside a macOS `.app` bundle (superseding unpublished `v1.2.3` tag).

## [1.2.2] - 2026-12-30

### UI & Visual Polish
- Locked Nem-Obsidian `#424242` / `#9E9E9E` scrollbar handles across scrollable panels.
- Demoted the talent-win Overview hero `COPY BUILD` CTA so KeystoneLoot `COPY STRING` remains the sole solid Blaze Orange CTA.
- Enforced strictly proportional Farm Next bars for small `< 0.01%` upgrade gains and aligned the full 5-step integer typography scale across all views.

## [1.2.1] - 2026-12-29

### UI & Visual Polish
- Achieved Nem-Obsidian Desktop Suite Round 3 flagship parity: moved the brand lockup to a top-left `28x28` Emerald PNG icon with a split `Nem Sim Coach` title inside a standardized `52px` top bar with a recessed `#090909` tab well, and adopted the canonical achromatic dark surface ladder (`#090909`–`#262626`) with a hard `12px` typography floor across all views.
- Refined the Overview, Gains, and Farm Next views: right-aligned `1T`/`5T`/`8T` Gains table columns with a bronze sort header and non-shifting row `#1` stripe, normalized Farm Next bars (`gain/max_gain`), separated the `#1 ACTION` pill and sole solid orange `COPY STRING` CTA, differentiated the neutral `RAID` badge from gold `TIER`, and shortened the `SLICE` hero tile label to fit cleanly at `1180x720` and `1366–1440px`.

## [1.2.0] - 2026-12-28

### External Data & Catalogs
- Added Raidbots static JSON catalog integration (`talents.json`, `equippable-items-full.json` with signed `i32` expansion support across all 111,326 items, `enchantments.json`, and `bonuses.json`) alongside `wago.tools/api/builds` drift detection with ETag `304` revalidation, payload validation self-healing, and offline fallback.
- Added Bloodmallet `/chart/get` JSON integration (trinkets, races, and polymorphic `secondary_distributions`) with HTTP `200` `status == "error"` handling and `>= 12h` (`43200s`) TTL caching.

### Testing
- Expanded the workspace test suite to `246` passing tests with offline fixtures and guard-mutation coverage.

## [1.1.0] - 2026-12-27

### Weekly Plan Tab
- Added the **Weekly Plan** tab (`Ctrl+7`) combining Great Vault selection, Crest upgrade planning, and Mythic+ Droptimizer farm targets into a single weekly upgrade workflow.
- Added `/simc` parsing for Great Vault slots, Mistcrest currencies, and loot specialization, with manual Vault draft editing, `UpgradeCatalog` support, and automatic `bonuses.json` refresh.
- Added legal Vault and Crest upgrade simulations with isolated run publishing, off-thread loading, per-character/spec canonical state persistence, staleness detection, and zero-character empty-state routing.
- Added Mythic+ dungeon expected-value (EV) ranking with loot-pool intersection and noise filtering.

### Documentation
- Made macOS Gatekeeper first-launch quarantine instructions (`xattr -cr "/Applications/Nem Sim Coach.app"` and System Settings fallback) prominent in `README.md`.

## [1.0.0] - 2026-12-26

### In-App Self-Updater
- Added SHA-256 verified in-app updates on Windows, replacing `NemSimCoach.exe` and companion `simcoach.exe` in lockstep with a prompt-to-close install flow.
- Added active-job guards across all four background slots (local sim runner, Raidbots report import, Raidbots static data download, and workspace loader) plus a `simcoach.exe` companion-process lock check before applying an update.
- Added automatic rollback on failed installs and startup cleanup of leftover staging files.

### Windows Installer
- Added a per-user Windows `Setup.exe` installer (Inno Setup 6, zero UAC prompts) bundling `NemSimCoach.exe`, `simcoach.exe`, and license notices into `%LOCALAPPDATA%\Programs\Nem Sim Coach\`.
- Added running-binary lock checks on both `NemSimCoach.exe` and `simcoach.exe`, Start Menu and optional Desktop shortcuts, and clean uninstallation that preserves saved user data in `%LOCALAPPDATA%\NemSimCoach` by default.

## [0.7.4] - 2026-12-25

### Release Hardening & Quality
- Hardened Windows and macOS release binaries with scrubbed PDB and local paths, fat LTO, and Windows static CRT (`+crt-static`, removing the `VCRUNTIME140.dll` runtime dependency).
- Added POSIX PID overflow validation (`i32::try_from`), a thread-safe `AtomicBool` screenshot flag, safe `Option` matching, and expanded CLI and headless UI test coverage.

## [0.7.3] - 2026-12-24

### Architecture & Engine
- Extracted SimulationCraft profile parsing (`engine::simc_profile`) and profile/stage protocol generation (`engine::protocol`) out of the desktop runner into the core engine crate, decoupling `sim_runner` from `eframe::egui`.
- Consolidated WoW class/spec metadata, canonical slot labels, FNV-1a hashing (`engine::wow`), and unified `.simc` item-line parsing (`engine::simc_input`) into a single source of truth shared across ranking, KeystoneLoot, JSON2 parsing, theme colors, and imports.
- Unified Raidbots static data parsing into a single-pass `engine::raidbots_catalog::RaidbotsCatalog` artifact with load-or-wait synchronization, file-mtime reload detection, and resilient `rb_equippable-items.json` item-metadata loading so Top Gear still enforces uniqueness and max-1 category rules when `rb_instances.json` is missing or unreadable.

### Reliability & Hardening
- Extracted `atomic_fs` with transactional backup-and-restore `commit_batch` rollback across Raidbots static installs, local sim publishing, and report imports.
- Unified hardened HTTPS transport, strict allowlist and redirect validation, dynamic package-version `User-Agent`, rapid (~100 ms) header and body cancellation against FIN-ignoring stalled peers, restored 2.0 s updater header-stall timeouts, and native shell-free URL opening (`ShellExecuteW`/`open`/`xdg-open`) in `net_http`.
- Added panic-safe `LoadingGuard` RAII cleanup for shared Raidbots catalog loading.

### Performance & Desktop State
- Extracted headless `WorkspaceState`, generic `JobSlot` background worker polling across all five workers, and a unified throttled `ReadinessProbe` eliminating all remaining uncached UI-thread filesystem `stat()` calls while keeping pre-launch `simc` verification uncached.

## [0.7.2] - 2026-12-24

### Accuracy & Engine
- Scoped ranking to each report's own stage set so items missing the active ranking stage display as unsimmed and sort last on load and focus switches.
- Fixed `Focus::Both` error propagation so reports with only a 2T or 3T encounter do not understate combined error.
- Enforced strict `.simc` input-definition resolution (`best_for` precedence) so imports without a matching `.simc` prefer their own overrides and never borrow partial or tied profiles from other runs.
- Consolidated multi-word spec slug and alias handling so Beast Mastery Hunter resolves consistently across Raidbots imports and the local sim runner.

### Reliability & Hardening
- Closed cancel-versus-commit races with atomic rollback protection so cancelled runs and Raidbots imports write nothing and failed commits restore prior files.
- Attached local SimulationCraft child processes to a Windows Job Object (`KILL_ON_JOB_CLOSE`) and added automatic cleanup of stale staging directories.
- Switched unsuffixed local Raidbots imports to content-hashed identifiers and merged metadata and `.simc` inputs across suffixed sibling stages.
- Hardened run-cache invalidation for `candidates.json` and `.simc` edits and prevented parse errors from being cached as empty results.
- Preserved the active character selection across background snapshot inserts and removals, falling back cleanly if the selected character is deleted.
- Surfaced explicit warning toasts with log tails when Top Gear Pass 2 falls back to Pass 1 results, and hardened live progress bar streaming with bounded line caps.

### Performance
- Added selective Simbot scanning, lazy `ItemDb` loading, preserved Raidbots stage caches with shared `Arc` reuse, visible-run refocusing, farm-target caching, and throttled `simc` readiness checks.

## [0.7.1] - 2026-12-23

### Performance
- Added a selective JSON byte scanner for SimC stage outputs and Raidbots data, skipping large unused subtrees for faster report loading.
- Replaced per-character item database cloning with an O(1) shared `ItemDb` overlay and cached parsed stage results across Raidbots reloads.

### Reliability & Hardening
- Added cancellable HTTP body streaming with prompt socket shutdown and reader cleanup so cancelling stalled Raidbots downloads never leaks threads or connections.
- Hardened atomic writes and Top Gear Pass 2 merging so disk-full errors, corrupt outputs, or failed stage merges preserve existing files and Pass 1 results without leftover temporary files.
- Hardened local SimulationCraft execution and cancellation: explicit `input=` arguments for paths with spaces, Unicode, or `=`, non-blocking cancel when child processes hold pipes open, bounded log ring buffers, and rejection of empty or truncated `json2` outputs.
- Added a 1 MiB decompression limit on KeystoneLoot decoding, non-finite delta and bounds guards in ranking, and file-size change detection for run cache invalidation.

### CLI & Visual Polish
- Added Windows PE VersionInfo metadata to `simcoach.exe` and strict `-h`/`--help` and argument parsing with clean exit codes.
- Updated README cover art and V4A app icons.

## [0.7.0] - 2026-12-22

### Accuracy & Engine
- Hardened Top Gear 2H/OH safety: emits `off_hand=empty` on 2H swaps, blocks illegal 2H+OH combinations, and fails closed when Raidbots metadata is missing.
- Switched Demon Hunter Mythic+ simulations to `DungeonRoute`, avoiding `DungeonSlice` `rc=71` crashes and inaccuracy warnings.
- Added pre-flight healer spec guard and Augmentation Evoker advisory before running simulations.
- Preserved `embellishment=` tokens (ignoring `embellishment=none`), enforced the max-2 embellishment cap (`itemLimit` category `512`), and deduplicated unique-equipped weapons and Plume trinkets (`itemLimit` category `704`).
- Updated 40-spec weapon-table accuracy: Survival Hunter 2H Axes/Swords and dual-wield 1H/Daggers, Devourer Demon Hunter (`1480`) Intellect Daggers, Outlaw Rogue off-hand-only Daggers, and exclusion of cosmetic warglaive (`258045`) and `nonSeasonal` Sporefall drops.
- Improved socket/gem fallback handling, fixed Raidbots import whitespace, metadata, and slot-preservation edge cases, and bounded Top Gear combo generation.

## [0.6.0] - 2026-12-22

> **Important upgrade note:** Previously saved Droptimizer and Top Gear reports keep their older scores until re-simmed. Re-run existing sims after upgrading to benefit from the enchant/gem carry-over and unique-equipped duplicate ring/trinket fixes.

### Accuracy & Engine
- Matched `.simc` definitions by `run.id` stem before fallback so multi-run imports always resolve the right profile (S1).
- Carried equipped `enchant_id` and socket-verified `gem_id` into Droptimizer candidates, fixing a measured 1.3–2.1% DPS bias (S2).
- Blocked duplicate unique-equipped rings and trinkets across paired slots while preserving same-slot upgrades (S3).
- Added Devourer Demon Hunter (`1480`, Intellect) across all 40 specs (S6).
- Added off-hand, shield, dual-wield, and 2H `off_hand=empty` support with a strict 2H+off-hand skip guard except for Fury Warrior (S7).
- Canonicalized `engine::rank::ranking_tag` for consistent 5T/AoE ranking.

### Reliability & Performance
- Switched non-Latin character names to deterministic hashed slugs while keeping ASCII slugs unchanged (S4).
- Made talent truncation UTF-8 safe (S5).
- Cached KeystoneLoot strings and `/simc` hash with `Arc<RunData>` (S8).
- Added a deletion-aware background loader keyed by `<class>/<char>` (S9/S22).
- Improved Raidbots import reliability with distinct error messages, worker disconnect handling, and an Import Cancel button (S10/S11).
- Switched the `simc` output reader to lossy UTF-8 so non-UTF-8 output never aborts a run (S12).
- Enforced a 1 MiB `/simc` paste cap before layout (S14).
- Added a zero-DPS baseline guard to prevent divide-by-zero or NaN deltas (S18).

### UI & Visual Polish
- Added responsive layouts across `1180x720` to `1920x1080` plus scrollable right rail and Talents table (S13).
- Upgraded contrast to WCAG-AA, added keyboard shortcuts and focus rings, and exposed full 8T visibility.
- Added `Focus::Both` mean whiskers and trade-off note, Gold setup banner, and Focus-aware KeystoneLoot refresh.
- Added Runs DS vs M+ stage pills, `GEAR`/`TALENTS` badges, `STAT WEIGHTS` run provenance, and a `Ctrl+Shift+C` error toast.

## [0.5.1] - 2026-12-18
- Updated app icons to C1 Emerald Green.

## [0.5.0] - 2026-12-17
- Switched to a Defender-safe notify-only update checker using `ShellExecuteW` launch and clean glyph rendering.

# Changelog

All notable changes to **Nem Sim Coach** are documented in this file.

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

# Nem Sim Coach

Turn your SimulationCraft results into ranked upgrades, farm targets and talent comparisons.

[Build and start the app](#build) · [Prepare your results folder](#folder-layout-it-reads)

![Nem Sim Coach Overview for Nemreaper, a Subtlety Rogue: the top action is Sickening Signet of Atroxus at +2.02% M+ route DPS, with gains by fight style and dungeons ranked by best upgrade](Docs/Images/Overview-Nemreaper.png)

*Overview of a real SimulationCraft scan for Nemreaper (Subtlety Rogue, item level 334) from 2026-11-19, with 85 profilesets ranked by M+ route gain. The top action is Sickening Signet of Atroxus: +0.87% at 1 target, +1.81% at 5 targets and +2.02% on the M+ route. Farm Next groups the upgrades by dungeon, and the KeystoneLoot string covers the items worth farming.*

## Availability and first use

**Source build available.** No packaged public release is available on this repository as of 2026-12-16. Requires Rust **1.96 or newer**, SimulationCraft results in `json2` format, and the folder layout below. Raidbots static data is not bundled.

1. Build the app using the commands below.
2. Run SimulationCraft yourself and place its JSON output under `<class>/<character>/sims/out/`, following the supported filename tags below.
3. Launch `NemSimCoach --root <folder>`. Choose **M+**, **Raid** or **Both**, then review **Overview**, **Upgrades** or **Farm Targets**.

The app only reads your results. It does not run simulations or change your gear. No simulation results are included in this public repository, so the app shows data only after you add your own SimC output.

## What it shows

- **Overview** — the single best action, the top gains, and the next farm targets.
- **Upgrades** — every candidate ranked by % DPS change, with the error range and a noise flag
  (a gain smaller than twice the combined error is marked as noise).
- **Farm Targets** — drops grouped by dungeon or raid boss, with a KeystoneLoot v3 import string
  built from the items you tick.
- **Talents** — talent profilesets ranked, with copy buttons for each build.
- **Runs** — every sim run found on disk.

Ranking follows the **RANK BY** switch: M+ (route, slice, 5 target, 8 target), Raid (1 target),
or both.

![Nem Sim Coach Upgrades page listing all 37 upgrades from the 2026-11-19 scan with 1 target, 5 target and M+ route DPS changes and each item's source](Docs/Images/Upgrades-Nemreaper.png)

*The Upgrades page for the same scan: 85 items simmed, 37 upgrades, 13 within noise and 35 losses. Each row shows the % DPS change at 1 target, 5 targets and on the M+ route, with its error range, and where the item comes from. Tier rows show the SimC profileset name under the item.*

## Build

Requires Rust 1.96 or newer.

```
cd App
cargo build --release
```

This builds two programs:

- `NemSimCoach` — the window.
- `simcoach` — a command-line report: `simcoach report <char-dir> <run-id> [m+|raid|both] [--raidbots <dir>]`.

## Folder layout it reads

```
<root>/
  shared/raidbots/          Raidbots static data (rb_equippable-items.json, rb_instances.json)
  <class>/<character>/
    candidates.json         optional item names and sources
    sims/*.simc             SimC inputs with profilesets
    sims/out/<run>_<tag>.json   SimC json2 output, tag = 1t, 5t, 8t, rt, ds
```

The window finds `<root>` by searching upward for `shared/raidbots`, or takes `--root <folder>`.
Raidbots data is not included in this repository.

## Fonts

Barlow and IBM Plex Mono, under the SIL Open Font License (`App/licenses/`).

## License

MIT. See `LICENSE`. The bundled fonts keep their own license (above).

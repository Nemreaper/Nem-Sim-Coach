# Nem Sim Coach

A read-only desktop viewer for SimulationCraft results in World of Warcraft. You run SimC
yourself. Nem Sim Coach reads the JSON it writes, ranks every candidate, and tells you what to
equip now, what to farm next, and which talent build wins.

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

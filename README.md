# Nem Sim Coach

Read-only desktop viewer that turns your SimulationCraft `json2` output into ranked upgrades, farm targets, KeystoneLoot strings, and talent comparisons.

[Download latest release](https://github.com/Nemreaper/Nem-Sim-Coach/releases/latest) · [Folder layout](#usage) · [Nem's Nexus Discord](https://discord.gg/jCp23AmQ6P)

![Nem Sim Coach cover showing the Overview and Upgrades views of a real scan](images/cover.png)

*Branded overview built from a real Sim Coach scan. Full app captures are under Screenshots.*

<details>
<summary>Screenshots</summary>

![Nem Sim Coach Overview for Nemreaper, a Subtlety Rogue: the top action is Sickening Signet of Atroxus at +2.02% M+ route DPS, with gains by fight style and dungeons ranked by best upgrade](images/Overview-Nemreaper.png)

*Overview of a real SimulationCraft scan for Nemreaper (Subtlety Rogue, item level 334) from 2026-11-19, with 85 profilesets ranked by M+ route gain. The top action is Sickening Signet of Atroxus: +0.87% at 1 target, +1.81% at 5 targets and +2.02% on the M+ route. Farm Next groups the upgrades by dungeon, and the KeystoneLoot string covers the items worth farming.*

![Nem Sim Coach Upgrades page listing all 37 upgrades from the 2026-11-19 scan with 1 target, 5 target and M+ route DPS changes and each item's source](images/Upgrades-Nemreaper.png)

*The Upgrades page for the same scan: 85 items simmed, 37 upgrades, 13 within noise and 35 losses. Each row shows the % DPS change at 1 target, 5 targets and on the M+ route, with its error range, and where the item comes from. Tier rows show the SimC profileset name under the item.*

</details>

## Download and install

Download the portable Windows x64 ZIP from [GitHub Releases](https://github.com/Nemreaper/Nem-Sim-Coach/releases/latest) and extract it to any folder.

The archive contains two standalone binaries:
- `NemSimCoach.exe` for the desktop window
- `simcoach.exe` for CLI reports: `simcoach report <char-dir> <run-id> [m+|raid|both] [--raidbots <dir>]`

### Build from source

Requires **Rust 1.96 or newer**.

```powershell
cd App
cargo build --release
```

This builds `NemSimCoach` and `simcoach` under `App/target/release/`.

## Usage

The app is read-only: it reads your local SimulationCraft output without running sims or changing gear. No sim results or Raidbots static data are bundled in this repo.

1. Run SimulationCraft with `json2` output and place the files under `<class>/<character>/sims/out/` using the layout below.
2. Launch `NemSimCoach --root <folder>` (or let it search upward for `shared/raidbots`).
3. Pick **M+**, **Raid**, or **Both** in the **RANK BY** switch, then inspect **Overview**, **Upgrades**, **Farm Targets**, **Talents**, or **Runs**.

### Folder layout

```text
<root>/
  shared/raidbots/              Raidbots static data (rb_equippable-items.json, rb_instances.json)
  <class>/<character>/
    candidates.json             optional item names and sources
    sims/*.simc                 SimC inputs with profilesets
    sims/out/<run>_<tag>.json   SimC json2 output (tag = 1t, 5t, 8t, rt, ds)
```

### Views

- **Overview:** Top single action, biggest gains, and next dungeons or bosses to farm.
- **Upgrades:** Every candidate ranked by % DPS change with error range and a noise flag (gains smaller than 2x combined error).
- **Farm Targets:** Drops grouped by dungeon or raid boss, with a KeystoneLoot v3 import string built from checked items.
- **Talents:** Ranked talent profilesets with copy buttons.
- **Runs:** Every sim run detected on disk.

## More Nem projects

**WoW Addons** ([Nem's Nexus Discord](https://discord.gg/jCp23AmQ6P)):
- [Nem: DPS Alerts](https://github.com/Nemreaper/NemDpsAlerts) · [Nem: Tank Alerts](https://github.com/Nemreaper/NemTankAlerts) · [Nem: Healer Alerts](https://github.com/Nemreaper/NemHealerAlerts) · [Nem: Pet Alerts](https://github.com/Nemreaper/NemPetAlerts) · [Nem: UI Swap](https://github.com/Nemreaper/NemUISwap)

**WoW Tools & Guides:**
- [Nem WoW Keybinds](https://github.com/Nemreaper/Nem-WoW-Keybinds) · [Nem Sim Coach](https://github.com/Nemreaper/Nem-Sim-Coach) · [Nem PvP Coach](https://github.com/Nemreaper/Nem-PvP-Coach) · [Nem: Blitz Caller](https://github.com/Nemreaper/Nem-Blitz-Caller)

**Editor Themes & Orca Plugins:**
- [Nem Obsidian for Orca](https://github.com/Nemreaper/Nem-Obsidian-Orca) · [Nem Obsidian for VS Code](https://github.com/Nemreaper/Nem-Obsidian-VSCode) · [Nem Voice for Orca](https://github.com/Nemreaper/Nem-Orca-Voice-Plugin)

## License

MIT License. See [LICENSE](LICENSE). Bundled fonts (Barlow and IBM Plex Mono) use the SIL Open Font License (`App/licenses/`).

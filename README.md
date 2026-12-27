# Nem Sim Coach

Desktop app that runs local SimulationCraft sims or imports Raidbots reports into ranked upgrades, farm targets, KeystoneLoot strings, and talent comparisons.

![Windows x64](https://img.shields.io/badge/Windows-x64-2B7FFF?style=flat-square&labelColor=14181F&logo=windows&logoColor=white)
![macOS Universal](https://img.shields.io/badge/macOS-Universal_(Apple_Silicon_%26_Intel)-3A4252?style=flat-square&labelColor=14181F&logo=apple&logoColor=white)
[![Latest Release](https://img.shields.io/github/v/release/Nemreaper/Nem-Sim-Coach?style=flat-square&label=Release&labelColor=14181F&color=FF6A00)](https://github.com/Nemreaper/Nem-Sim-Coach/releases/latest)

[Download (Windows & macOS)](https://github.com/Nemreaper/Nem-Sim-Coach/releases/latest) · [Install guide](#download-and-install) · [Usage](#usage) · [Nem's Nexus Discord](https://discord.gg/jCp23AmQ6P)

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

Grab the latest release for your OS from [GitHub Releases](https://github.com/Nemreaper/Nem-Sim-Coach/releases/latest):

| Platform | Download File | Install & Run |
|---|---|---|
| **Windows** (`x64`, recommended) | `Nem-Sim-Coach-vX.Y.Z-windows-x64-setup.exe` | Per-user installer (no admin UAC); installs `NemSimCoach.exe` and `simcoach.exe` to `%LOCALAPPDATA%\Programs\Nem Sim Coach\`, adds a Start Menu shortcut (optional Desktop shortcut), and works seamlessly with in-app updates |
| **Windows** (`x64`, portable) | `Nem-Sim-Coach-vX.Y.Z-windows-x64.zip` | Extract anywhere and run `NemSimCoach.exe` (also includes `simcoach.exe`, no installer) |
| **macOS** (`Universal` — Apple Silicon & Intel) | `Nem-Sim-Coach-vX.Y.Z-macos-universal.zip` | Unzip and drag `Nem Sim Coach.app` into **Applications** |

- **Uninstall (Windows installer):** Close `NemSimCoach.exe` and `simcoach.exe`, then uninstall **Nem Sim Coach** from Windows **Installed apps** / **Add or remove programs**. Saved data in `%LOCALAPPDATA%\NemSimCoach` is preserved by default unless you opt in during interactive uninstall. In-app executable updates do not bump the Add/Remove Programs version number until `Setup.exe` is re-run.

> [!IMPORTANT]
> **macOS First-Launch (Unsigned App):** Community builds are ad-hoc signed and not Apple-notarized, so macOS Gatekeeper quarantines the download on first launch.
> 1. Unzip and copy `Nem Sim Coach.app` to `/Applications`.
> 2. Run once in Terminal to clear macOS Gatekeeper quarantine:
>    ```bash
>    xattr -cr "/Applications/Nem Sim Coach.app"
>    ```
> 3. **Alternative (GUI):** Try to open `Nem Sim Coach.app` once, then go to **System Settings -> Privacy & Security -> Open Anyway**.

> [!NOTE]
> **Windows SmartScreen:** If Windows warns on first run, click **More info** -> **Run anyway**.

### Build from source

Requires **Rust 1.96 or newer**.

```sh
cd App
cargo build --release
```

This builds `NemSimCoach` and `simcoach` under `App/target/release/`.

## Usage

Everything runs locally with no account required. Neither SimulationCraft nor Raidbots static item data is bundled in this repo.

1. Launch Nem Sim Coach and click **Download Raidbots Data** (one-click HTTPS download for item names and drop sources). For local sims, Nem Sim Coach auto-detects an existing SimulationCraft install on Windows and macOS; if you don't have it yet, click **Get SimulationCraft** to install the official build from `simulationcraft.org`, then click **Re-scan** (or pick **Browse local simc…**).
2. Open **Sim & Import**, then choose either path:
   - **Run Local Sim:** Paste your in-game `/simc` addon output, pick your mode (**Top Gear**, **Droptimizer** with Track/Item Level selector, **Quick Sim**, or **Stat Weights**), and click **Run Local Sim**.
   - **Import Raidbots Report:** Paste a public `https://www.raidbots.com/simbot/report/...` link and click **Import Report**, or click **Open local JSON…** for an existing `json2` file.
3. Pick **M+**, **Raid**, or **Both** in the **RANK BY** switch, then inspect **Overview**, **Upgrades**, **Farm Targets**, **Talents**, or **Runs**.

### Views

- **Overview:** Top single action, biggest gains, and next dungeons or bosses to farm.
- **Upgrades:** Every candidate ranked by % DPS change with error range and a noise flag (gains smaller than 2x combined error).
- **Farm Targets:** Drops grouped by dungeon or raid boss, with a KeystoneLoot v3 import string built from checked items.
- **Talents:** Ranked talent profilesets with copy buttons.
- **Runs:** Every sim run detected on disk.
- **Sim & Import:** Run local SimulationCraft protocols (Top Gear, Droptimizer, Quick Sim, Stat Weights) or import Raidbots reports and local `json2` files.

## CLI & power-user workflow (optional)

If you already manage SimulationCraft runs on disk, both Windows (`simcoach.exe` alongside `NemSimCoach.exe`) and macOS (`Nem Sim Coach.app/Contents/MacOS/simcoach`) releases include the standalone `simcoach` CLI binary (or build both from source):

```sh
simcoach report <char-dir> <run-id> [m+|raid|both] [--raidbots <dir>]
NemSimCoach --root <folder>
```

Expected folder layout when pointing `--root` at an existing workspace:

```text
<root>/
  shared/raidbots/                Raidbots static data (rb_equippable-items.json, rb_instances.json)
  <class>/<character>/
    sims/candidates.json          optional item names and sources
    sims/*.simc                   SimC inputs with profilesets
    sims/out/<run>_<tag>.json     legacy SimC json2 output (tag = 1t, 2t, 3t, 5t, 8t, rt, ds)
    Runs/<run>/Out/<tag>.json     protocol run json2 output (with optional Runs/<run>/meta.json)
```

## More Nem projects

**WoW Addons** ([Nem's Nexus Discord](https://discord.gg/jCp23AmQ6P)):
- [Nem: DPS Alerts](https://github.com/Nemreaper/NemDpsAlerts) · [Nem: Tank Alerts](https://github.com/Nemreaper/NemTankAlerts) · [Nem: Healer Alerts](https://github.com/Nemreaper/NemHealerAlerts) · [Nem: Pet Alerts](https://github.com/Nemreaper/NemPetAlerts) · [Nem: UI Swap](https://github.com/Nemreaper/NemUISwap)

**WoW Tools & Guides:**
- [Nem WoW Keybinds](https://github.com/Nemreaper/Nem-WoW-Keybinds) · [Nem WoW Forever Keybinds](https://github.com/Nemreaper/Nem-WoW-Forever-Keybinds) · [Nem Sim Coach](https://github.com/Nemreaper/Nem-Sim-Coach) · [Nem PvP Coach](https://github.com/Nemreaper/Nem-PvP-Coach) · [Nem: Blitz Caller](https://github.com/Nemreaper/Nem-Blitz-Caller)

**Editor Themes & Orca Plugins:**
- [Nem Obsidian for Orca](https://github.com/Nemreaper/Nem-Obsidian-Orca) · [Nem Obsidian for VS Code](https://github.com/Nemreaper/Nem-Obsidian-VSCode) · [Nem Voice for Orca](https://github.com/Nemreaper/Nem-Orca-Voice-Plugin)

## License

MIT License. See [LICENSE](LICENSE). Bundled fonts (Barlow and IBM Plex Mono) use the SIL Open Font License (`App/licenses/`).

Official [SimulationCraft](https://github.com/simulationcraft/simc) builds are licensed under the **GPL-3.0**, installed separately from official [simulationcraft.org](https://www.simulationcraft.org/download.html) and auto-detected locally. Raidbots static item data is provided by [Raidbots](https://www.raidbots.com/) and downloaded over HTTPS into your local app data folder on demand. Neither is bundled in this repository or its release archives.

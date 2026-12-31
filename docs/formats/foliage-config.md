# Foliage dynamics settings: `config/foliage.ron` v1

Spec 141 § 11.2, § 15 (ADR-10904, ADR-10994). A new file family in format batch 4 (`foliage-config`): the
project's foliage dynamics settings. Reader: `regia_render::foliage_dynamics::FoliageConfig`
(`FoliageConfig::load(project_root)`). Agent: `foliage.dynamics` and `foliage.set_dynamics`
([agents/foliage-dynamics.md](../../book/agents/foliage-dynamics.md)). Fuzz target `foliage-config`; corpus
`foliage-config/v1.ron`; `regia upgrade-project` checks a v1 file and refuses any other version.

**A missing file is the defaults**: a project without `config/foliage.ron` behaves exactly as before (no
change to any frame). Every section exists in v1, including fields reserved for follow-up systems
(trample classes, resistance, rustle), so the format does not change when they are wired. `field_drives_sway`
is wired: `FoliageSway` materials read the wind field's mean at the view (spec 141 § 11.1, ADR-14802).

## v1

RON. `format_version` is read before the typed parse, so a newer file is refused by its version
(`foliage_config_version`). Unknown fields are refused at every depth and every range is checked
(`foliage_config_invalid`; the message names the field). Every field may be left out and takes its default.

```ron
(
    format_version: 1,
    tier: Some("steam_deck"),        // force a tier by name; None = the device's tier
    tiers: [                         // rows that replace the default row of the same name (or add one)
        (
            name: "steam_deck",
            t1_plants: 4096,         // T1 slots (0: T0 only), <= 4194304
            t1_modes: 8,             // modes a T1 plant integrates, <= 16
            bones: 32768,            // bones the bone pass rebuilds per frame, <= 16777216
            t2_plants: 64,           // contact (T2) slots, <= 65536
            pushers: 16,             // pushers that move T1 plants, <= 1024
            grass_blades: 262144,
            trample_texels: 256,     // trample window edge, <= 4096
            trample_texel_m: 0.25,   // > 0
            wind_volume: (64, 16, 64), // near wind volume cells, each <= 512 ((0, 0, 0): analytic only)
            wind_cell_m: 4.0,        // > 0
            wind_every_second_tick: true,
            gpu_ms: 0.5,             // recorded budget of all foliage passes, >= 0
        ),
    ],
    t1_distance_m: 120.0,            // plants beyond it stay T0, 0..=10000
    t0_modes: 4,                     // modes T0 evaluates, 0..=4
    trample_classes: [               // spec 141 § 6.4 (hold, then spring-back)
        (name: "lawn", hold_s: 0.5, recovery_s: 1.5),
        (name: "meadow", hold_s: 2.0, recovery_s: 8.0),
        (name: "tall_grass", hold_s: 5.0, recovery_s: 30.0),
        (name: "crushed", hold_s: 30.0, recovery_s: 120.0),
    ],
    resistance: (                    // spec 141 § 6.5
        characters: true,
        bodies_max_kg: 2000.0,       // heavier bodies are not slowed
        caps: [(class: "lawn", cap: 0.0), (class: "tall_grass", cap: 0.1), (class: "dense_shrub", cap: 0.4)],
    ),
    rustle: (enabled: true, voices: 8, max_rate_hz: 4.0), // spec 141 § 6.6; voices <= 64
    field_drives_sway: false,        // FoliageSway reads the wind field's mean at the view (spec 141 § 11.1, ADR-14802)
)
```

## Default tiers (spec 141 § 15.1)

| Tier | T1 plants × modes | Bones | T2 | Pushers | Grass blades | Trample | Near wind volume | GPU ms |
|---|---|---|---|---|---|---|---|---|
| `desktop_high` | 65,536 × 16 | 1,048,576 | 1,024 | 64 | 4 M | 512 × 0.125 m | 128×32×128 @ 2 m | 0.35 |
| `desktop_low` | 16,384 × 8 | 262,144 | 256 | 32 | 1 M | 256 × 0.25 m | 64×16×64 @ 4 m | 0.40 |
| `macos` | 16,384 × 8 | 262,144 | 256 | 32 | 1 M | 256 × 0.25 m | 64×16×64 @ 4 m | 0.40 |
| `steam_deck` | 8,192 × 8 | 65,536 | 128 | 16 | 512 k | 256 × 0.25 m | 64×16×64 @ 4 m, every second tick | 0.50 |
| `ios` | 4,096 × 4 | 32,768 | 64 | 8 | 256 k | 128 × 0.25 m | 32×8×32 @ 4 m, every second tick | 0.50 |
| `android` | 2,048 × 4 | 16,384 | 32 | 8 | 128 k | 128 × 0.25 m | 32×8×32 @ 4 m, every second tick | 0.60 |
| `no_compute` | T0 only | — | — | — | — | — | analytic | — |

## Versions

| Version | Change | Migration |
|---|---|---|
| 1 | First version (format batch 4, ADR-10994). | — (`regia upgrade-project` checks a v1 file and leaves it byte for byte) |

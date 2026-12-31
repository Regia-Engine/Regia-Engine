# Rendering a hair groom

Author guide curves in meters, with point diameters tapering from root to tip. Keep
guides belonging to separate locks in distinct groups so interpolation preserves the
parting. `root_radius_m` bounds the scatter around each guide attachment. Set it
to zero to anchor every child at its guide root while neighboring guides still
influence the fibers toward their tips. Place the guides and their fallback card mesh in the same local coordinate
system. Use the card material's root-to-tip color, alpha and packed strand maps to
match the groom's silhouette and pigment at a distance.

Attach the groom with `render.hair_strands_set` on the mesh entity. A close desktop
view draws the full groom once its projected bounding diameter reaches 256 pixels.
Between 96 and 256 pixels the renderer draws progressively fewer fibers. Between
24 and 96 pixels the card silhouette gradually takes over. At 24 pixels or below
only the card remains. Android, iOS and web use cards or separately authored fur shells.

Tune `melanin` for pigment concentration, `red_melanin` for the pigment mix and
`roughness` for longitudinal highlight width. The azimuthal roughness softens the
lobes around the fiber. Point widths and the directional light affect self-shadow;
the light passes through more fibers at the roots of a dense groom.

For a reproducible lighting comparison, render the four-swatch lab and inspect its
strand frame beside its card control.

```sh
cargo run -p regia_render --example hair_strands_lab -- captures/hair
```

An approved RGBA8 reference can be checked by adding `--reference path/to/reference.png` to
the command. The comparison reports mean and 95th-percentile FLIP. Use a separate capture
directory so the reference remains available for later comparisons. The repository
reference path is `crates/regia_test_utils/goldens/hair_strand_studio.png`.
The first reference awaits approval. With the reviewed file in place, run
`cargo test -p regia_render --test hair_strand_golden -- --include-ignored`
to check it against the same thresholds (mean ≤ 0.025 and p95 ≤ 0.1).

The left column uses light hair, the right column dark hair. The top row uses the
long groom and the bottom row the short groom. See the [attachment method and error
codes](../agents/hair-strands.md).

## Hair that moves

Add the plugin to the app and `HairSim` to the entity whose material holds the groom:

<!-- ignore-reason: fragment: `app`, `commands` and `head` are the caller's app and hair entity -->
```rust,ignore
app.add_plugins(regia_framework::hair::HairSimPlugin);
commands.entity(head).insert(HairSim {
    colliders: vec![HairBodyCollider {
        entity: None, // rides the hair entity
        offset: Vec3::new(0.0, 0.08, 0.0),
        shape: ColliderShape::Sphere { radius: 0.1 },
    }],
    ..HairSim::default()
});
```

The entity gets a copy of the groom with a pose of its own, so other meshes sharing the
groom keep the authored shape. The simulation runs in fixed updates and gives the same
result at any frame rate. An agent makes the same changes with
[`hair.sim_set`](../agents/hair-dynamics.md).

- **Stiffness** acts per step and per segment. Lower `tip_stiffness` first for looser
  ends. Retune after a change to `step_hz` or to the number of points along the guides.
- **Gravity** is already part of the authored shape: an upright groom stays as authored,
  and one that tilts falls. Set `rest_down` when the groom was authored in another
  orientation.
- **Wind** comes from the scene's wind field, or from the scene wind when there is no
  field. The whole groom sees one sample. `wind_scale` adjusts it, and `air_drag` sets how
  fast the hair takes up the air's speed.
- **Colliders** push guide points, not the segments between them. Space the points closer
  together than the radius of the smallest collider.

`regia_animation::hair_sim::HairGuideSim` runs without a game world, for a preview or a
bake:

<!-- ignore-reason: fragment: `groom`, `root`, `wind`, `colliders` and `dt` are the caller's -->
```rust,ignore
let mut sim = HairGuideSim::from_groom(&groom, HairSimParams::default())?;
let input = HairStepInput { root, wind, colliders: &colliders };
sim.step(dt, &input)?;
let points = sim.world_positions();
```

`step` runs whole fixed steps and keeps the remainder. `seek` replays from the rest shape
and matches a straight run bit for bit. `checkpoint` and `restore` avoid the replay when
scrubbing. Results can differ in the last bits between platforms, so lockstep game rules must
not read them.

Limits: the hair does not twist or collide with itself, and its roots follow the entity
rigidly, not a deforming scalp. Strands write no motion vectors, so fast hair can smear
under temporal antialiasing. Android, iOS and web draw cards, so nothing is simulated
there.

# Batched collision contacts

Hosts running their own simulation use `regia_phys_core::query::contacts` without ECS.
`UnifiedQueryWorld::overlap_contacts_batch_into` accepts borrowed shapes, world poses and independent
`query::unified::QueryFilter` values. It writes a reusable `ContactBatch`: one range or error per
query into one contact array. `query(i)` borrows that query's answer. `contacts()` and `ranges()` expose
all answers. Contacts identify both the stable object id and its `HitSource` namespace.

```rust
use regia_phys_core::linalg::Transform;
use regia_phys_core::{Mode, Shape, Vec3};
use regia_phys_core::query::contacts::{ContactBatch, ContactQuery};
use regia_phys_core::query::unified::{EmptyBodyBackend, QueryFilter, StaticScene, UnifiedQueryWorld};

fn contact_batch_example() {
    // A radius-0.5 query sphere centered 1 m from a radius-1 static sphere overlaps it by 0.5 m.
    let target = Shape::sphere(Vec3::ZERO, 1.0);
    let probe = Shape::sphere(Vec3::ZERO, 0.5);
    let mut scene = StaticScene::new();
    scene.push_shape(42, Transform::IDENTITY, &target);
    let world = UnifiedQueryWorld::new(&scene, &EmptyBodyBackend);
    let pose = Transform::from_translation(Vec3::new(1.0, 0.0, 0.0));
    let inputs = [ContactQuery::new(&probe, pose, QueryFilter::ALL)];
    let mut result = ContactBatch::default();
    world.overlap_contacts_batch_into(&inputs, Mode::Strict, &mut result);
    let manifolds = result.query(0).expect("one input").expect("valid query");
    assert_eq!(manifolds[0].stable_id, 42);
    assert!((manifolds[0].points()[0].depth() - 0.5).abs() < 1.0e-5);
}
```

`overlap_contacts_into` is the single-query counterpart, writing a caller's contact Vec with retained
`ContactScratch`. `overlap_contacts_batch_with_executor` accepts the core `TaskExecutor`. Chunks always
contain 16 queries and merge in index order, independent of worker count. Within one query, contacts
sort by source, stable id and part indices; manifold and point order within a part pair is preserved.
Pure filters and unchanged geometry produce identical bits across workers. The batch does not modify
the world, contact caches, capture stream, solver state or strict physics hashes.

Warm up with the largest expected query/contact workload. The contact Vec, ranges, chunk outputs,
mesh candidates, cluster reduction arrays and mesh manifold scratch retain capacity. Growth can allocate. Mesh working storage
is also warmed per executor thread; the executor can allocate for scheduling. `SerialExecutor` keeps
scheduling on the caller. Custom static/body backends implement the new optional `overlap_contacts`
hook; the default reports `Unsupported`, so an unsupported backend cannot silently look empty.

## Depth and supported pairs

Normals point from query to target. `ContactPoint::depth()` is `max(-separation, 0)`, in meters.
`point` is the midpoint; `on_other - on_query = normal * separation` within floating-point rounding.
The 5 mm solver mesh rest offset is removed. For a sphere contained in a hull, the query adapter
reconstructs geometric witnesses from its center, radius and separation; solver anchors are unchanged.
Triangle/hull face and speculative GJK contacts store hull-surface anchors, so the adapter shifts
those anchors by half the gap to obtain a midpoint. Edge/edge and open-boundary midpoints are retained.
Coincident, crossing and zero-length capsule axes retain an analytic contact, using a perpendicular
normal and summed radii when closest axis points coincide. This query fallback uses feature id 0;
it also corrects the sphere-on-capsule-axis normal. The sphere/capsule degeneracy guard matches the
core's `1000 * f32::MIN_POSITIVE` squared-distance branch. A margin in `0..=0.02` meters optionally includes positive
gaps. Query shapes are spheres, capsules, boxes (hulls), convex hulls, or compounds of those.
Targets additionally include triangle meshes, height fields, compounds and half-spaces.

| Pair | Geometry method |
|---|---|
| Sphere/sphere, sphere/capsule, capsule/capsule | Analytic point/segment distances and summed radii |
| Sphere/hull (box included), capsule/hull | GJK closest points for separated cores; face/edge SAT for embedded cores |
| Hull/hull (box included) | Face and edge SAT, polygon clipping |
| Convex query/mesh or height field | Per-triangle analytic, GJK and SAT contacts, seam filtering and manifold clustering |

These are geometric **contact depths along the reported manifold normal**, computed by the same
scalar pair functions as single queries. They are not a global minimum translation vector for a
non-convex object or a solid interior distance for a triangle surface. Mesh/mesh, heightfield/mesh,
and concave query shapes are outside this contact-query contract and return `InvalidShape` when used
as queries. Triangle sources are supported as targets in `StaticScene`.

GJK uses at most 32 iterations, stops on repeated support indices or lack of distance decrease, and
uses `1000 * f32::MIN_POSITIVE` for squared search-direction degeneracy. The hull/rounded-core branch
switch is `100 * f32::EPSILON` meters. There is no EPA or newly introduced iteration tolerance.
Existing manifold feature selection uses the core's 0.005 m linear slop and capsule-face alignment
threshold 0.998; these affect selected contact features. This API adds no approximation based on
AABB overlap. Mesh normal clusters merge when both normal dot products exceed 0.996.
Each convex/triangle-source pair retains at most eight manifolds, selected by the
existing normal-cluster reduction. Analytic regression fixtures check depths to 0.00001 m; floating-point calculations do
not promise symbolic real-number exactness.

## ECS facade

`regia_physics::ContactBatchQuery { shape, pose, filter }` and `ContactBatch` provide the same retained
storage through `WorldQueries::overlap_contacts_batch_into(queries, options, executor, out)`.
Pass `ComputeExecutor` or `SerialExecutor` explicitly. Geometry conversions are cached until a query
shape changes. Per-query predicates run serially during broad-phase admission; narrow-phase work
runs on the supplied executor. Each answer contains collider handles and Entities. The existing
allocating `overlap_contacts_batch` and its signature remain available and use the core scheduler.
The existing single, sweep and signed-distance contacts share the same pair adapter.

## Agent protocol

`physics.overlap_contacts_batch` / tool `physics_overlap_contacts_batch` is a read-only heavy call:

```json
{"method":"physics.overlap_contacts_batch","params":{"queries":[
  {"shape":{"kind":"sphere","radius":0.5},"position":[0,0.3,0],"exclude_sensors":true},
  {"shape":{"kind":"box","half_extents":[1,0.5,1]},"position":[2,0.2,0],"exclude_sensors":false}
],"margin":0}}
```

It returns `{results: [{contacts, count} | {error}], count}` in input order, up to 10000 queries.
Each input uses the single-query shape/position/rotation syntax. A malformed request returns JSON-RPC `-32602` with the existing `F0002` code. Per-query backend errors use `contact_invalid_shape`, `contact_invalid_input` or
`contact_unsupported`. Valid queries beside an invalid backend query keep their answers. JSON and
RPC parsing allocate; the reusable Rust API is the per-tick path. Discover the contract through
`agent.schema` and `agent.guide {topic: "physics-contact-batch"}`.

Validation: `cargo test -p regia_phys_core --test contact_batch`,
`cargo test -p regia_physics --test contact_batch_reuse`,
`cargo test -p regia_agent_world --lib physics_contacts`, and
`cargo run --release -p regia_phys_core --example contact_batch_bench`.

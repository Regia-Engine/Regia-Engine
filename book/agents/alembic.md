# Alembic archives (library)

`regia_alembic` (ADR-17180) reads and writes Alembic archives, `.abc` files in the Ogawa container. It covers object
hierarchies, transforms, polygon meshes, curves and points, each static or animated. The crate depends on no other Regia
crate, so a tool outside the engine can link it alone.

There is no agent method and no editor import yet: this is the library both will use.

## Write curves

Every object belongs to a parent and has a time sampling. Create the object once, then write its samples in order:

```rust,wrap
use regia_alembic::{
    ArchiveWriter, CurveBasis, CurveType, CurvesSample, GeomParam, GeomScope, ObjectId, TimeSampling,
};

let mut archive = ArchiveWriter::create("hair.abc")?;
let time = archive.add_time_sampling(TimeSampling::uniform(1.0 / 24.0, 0.0)?)?;
let hair = archive.add_curves(ObjectId::ROOT, "hair", time)?;
for frame in 0..24u8 {
    let sway = f32::from(frame) * 0.01;
    archive.write_curves(
        hair,
        &CurvesSample {
            // One strand of four points; more strands follow in the same list.
            positions: vec![[0.0, 0.0, 0.0], [0.0, 0.1, 0.0], [sway, 0.2, 0.0], [sway * 2.0, 0.3, 0.0]],
            vertex_counts: vec![4],
            curve_type: CurveType::Cubic,
            basis: CurveBasis::CatmullRom,
            // Diameters, one per point.
            widths: Some(GeomParam::new(GeomScope::Vertex, vec![0.002, 0.002, 0.001, 0.0005])),
            ..CurvesSample::default()
        },
    )?;
}
archive.finish()?;
```

`finish` completes the file. An archive that was dropped before it is refused as `Error::Incomplete`.

- **First sample.** It fixes which optional parts (widths, normals, UVs, attributes) an object has, and how they are laid
  out. A later sample with other parts is refused, and the file stays as it was.
- **Repeated values.** An array equal to the one before it is stored once. A mesh with fixed topology stores its face
  lists a single time.
- **Checks.** The writer refuses a sample whose counts or indices do not fit together, and a cubic curve without a basis.
  Curves with an order per curve are not written.

`write_xform`, `write_poly_mesh` and `write_points` work the same way.

## Read an archive

```rust,wrap
use regia_alembic::{ArchiveReader, ObjectKind};

let mut archive = ArchiveReader::open("hair.abc")?;
let curves: Vec<_> = archive
    .objects()
    .filter(|(_, object)| object.kind() == ObjectKind::Curves)
    .map(|(id, object)| (id, object.sample_count()))
    .collect();
for (id, samples) in curves {
    println!("{} has {samples} samples", archive.path(id));
    for sample in 0..samples {
        let hair = archive.read_curves(id, sample)?;
        for strand in hair.curves() {
            println!("{} points", strand.len());
        }
    }
}
```

Opening an archive reads the hierarchy; samples are read on request. `archive.time_sampling(id)` gives the time of each
sample. A `GeomParam` may share values through indices: `get(i)` and `expanded()` resolve them.

## Files you do not trust

A damaged or hostile file gives an `Error`, never a panic. Every size in the file is checked against the length of the
file before memory is reserved. `ArchiveReader::with_limits` lowers the caps on objects, properties and depth
(`ReadLimits`). The guided fuzzer covers the reader as `alembic.read` ([Fuzzing](fuzzing.md)). The digests in a file are
not verified, so a changed position can go unnoticed.

## Conventions and limits

- Values are stored as given. The crate does not convert units or axes, and Alembic lists the corners of a face clockwise
  as seen from its front.
- Rotations are in degrees. `XformSample::matrix()` is for row vectors, with the translation in the last row.
- Not supported: archives in the older HDF5 container, subdivision surfaces, NURBS patches, cameras, lights, materials,
  face sets and layered archives. The reader lists such objects as `ObjectKind::Other` with their properties.
- The files have been read back with this crate only. Test an export in the application that will open it.

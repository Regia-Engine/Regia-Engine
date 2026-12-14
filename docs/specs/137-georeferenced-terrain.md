# 137 — Georeferenced terrain generation (P-250)

Status: implementation contract for v1 (12-02 O-PARITY ruling).

The editor generates an ordinary terrain from a square, meter-spaced 16-bit DEM
and an explicit WGS84 ellipsoidal anchor at the grid center. No online map service,
proprietary format or implicit geoid correction is involved. The source is PNG
or RAW, as in Terrain / New. Its heights are absolute ellipsoidal meters; the
existing height_range maps raw counts to those source heights. The anchor's
altitude is subtracted to put the terrain in a local frame. X is east, Y is up,
and negative Z is north; source row zero is north. Generation preserves rows: terrain row zero is
minimum Z, the north edge in this east/up/south frame, retaining every count
exactly. The anchor is not an
inferred CRS. Raster reprojection, geographic angular grids, geoid models and
network tile fetching require explicit future adapters; never label such input
as this meter-spaced DEM.

`georeference: (latitude_deg, longitude_deg, altitude_m)` is an optional terrain
importer setting in the `.meta` settings RON. Latitude is [-90,90], longitude
[-180,180], altitude [-12000,100000] meters, all finite. A georeferenced generation
requires a heightmap, vertex-centered samples, and at most 20 km grid width.
The existing terrain size and cell-size choices still apply. An omitted setting
retains existing generation exactly. The generated layer source `.meta` records
the anchor; the cook hashes the settings, while ordinary level/cooked formats
retain their existing shape. Reimport retains the setting and the original sample order. `.meta` remains v3 and
the released v2→v3 step is unchanged: `georeference` is an additive optional key of
the terrain importer's opaque settings, like the other per-importer keys no migration
rewrites. It must not introduce a v4 step, and the frozen v3 schema fingerprint does
not change (ADR-12607). Format documentation describes the key.

`editor.terrain_create` gains optional object `georeference`, as does the existing
New terrain dialog. The same checked plan and worker run for both. Preview via
`editor.terrain_georeference { georeference }` returns the anchor's ECEF position
and east/up/south basis using WGS84 a=6378137 m, inverse flattening=298.257223563.
This read method gives tools a double-precision reference frame without changing
an open level. Invalid anchors return `terrain_georeference_bad_params`.
Generation failures retain the existing staged-create cleanup/undo contract.

Acceptance: an equator/prime-meridian anchor has ECEF [6378137,0,0], east +Y,
up +X, south -Z in ECEF; pole and longitude boundary frames are finite and
orthonormal. A north-up DEM's complete count array stays unchanged, its world range
subtracts anchor altitude, and its layer sidecar retains the anchor after cook and publish.
Missing DEM, cell-centered registration, excessive extent and invalid numbers
refuse before IO. A v2 sidecar migrates to v3 with its settings text unchanged;
a v3 round trip and `regia upgrade-project` preserve the anchor. Ordinary terrain-create tests remain unchanged.

Sources: original composition of the terrain-create and sidecar workflows;
WGS84 constants and geodetic/ECEF definitions from NGA WGS84 public documentation
(https://earth-info.nga.mil/index.php?dir=wgs84&action=wgs84), and the local
East/North/Up basis from ESA Navipedia
(https://gssc.esa.int/navipedia/index.php/Transformations_between_ECEF_and_ENU_coordinates).

Format compatibility (ADR-12607): the terrain importer reads `georeference` from
the existing opaque settings text. The released `.meta` v3 schema fingerprint,
v2→v3 migration and frozen baseline stay unchanged. The format checker verifies
that compatibility; no generated hash update is required.

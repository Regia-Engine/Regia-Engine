# Physics capture: `.physrec` v1

ADR-15324. New file family `physrec`: one physics capture written so another machine can open it
without the project. Reader and writer: `regia_physics::recorder` (`write_physrec`, `read_physrec`,
`write_physrec_file`, `read_physrec_file`). A capture with no frames is refused (`capture_empty`).
Fuzz target `physrec`; corpus `physrec/v1.physrec`. A capture is a session file, not project content,
so `regia upgrade-project` does not plan it.

## v1

Little-endian binary. Magic `RGPR` (four bytes), then a `u32` version. Any version other than 1 is
refused before the frames are read (`physrec_bad_version`). A file shorter than the magic is
`physrec_truncated`. A file whose first four bytes are not `RGPR` is `physrec_bad_magic`. A count,
string or record that does not fit the remaining bytes, or that breaks the caps below, is
`physrec_corrupt`.

After the version:

1. **Header.** Capture id (`u64`), source label (`u32` byte length plus UTF-8), one channel byte,
   the byte cap (`u64`) and the frame count (`u32`). Channel bits, low to high: bodies, shapes,
   contacts, joints, queries, characters, broadphase, user.
2. **Frames.** Each frame is the step (`u64`), the fixed step length (`f32` seconds), the wall-clock
   time (`f64` seconds since the Unix epoch), then eight lists in this order: bodies, shapes,
   contacts, joints, queries, characters, broadphase, user draws. A list is a `u32` count and that
   many records. An empty list is a zero count.
3. **Records.** Floats are IEEE-754 little-endian. A vector is three `f32` values. A quaternion is
   four `f32` values, x y z w. An optional entity is a `u8` (`0` none, `1` then a `u64`). A string
   is a `u32` byte length plus UTF-8. Body and joint kinds and query and draw shapes are single
   byte tags.

The file does not store the in-memory byte estimate or a host pointer width. Segments are rebuilt
when the file is read: a step that does not follow the previous step opens the next segment. The
writer emits the same bytes for the same capture on every host.

**Caps.** A string is at most 1 MiB. A list holds at most 65 536 records. The frame count is checked
against the bytes still in the file before any frame is allocated. `read_physrec_file` refuses files
larger than 256 MiB (`MAX_PHYSREC_FILE_BYTES`) before loading them, and decoded in-memory captures are
bounded by `DEFAULT_CAP_BYTES` (2 GiB) regardless of the file's recorded `cap_bytes`. A file with
zero frames is refused (`capture_empty`).

**Fingerprint.** `regia_physics::recorder::physrec_schema_fingerprint()` states the layout;
`cargo xtask check-formats` hashes it into `format-hashes.ron`.

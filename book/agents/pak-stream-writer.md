# Streaming pak writer

`regia_asset::PakStreamWriter` writes an `.fpak` one entry at a time to a temporary file
beside the destination. It does not hold the pak in memory. It is for tools that pack large
content themselves (ADR-13215). `regia cook` still uses its own writer. The two produce the
same file for the same input.

| Call | What it does |
|---|---|
| `PakStreamWriter::create(path, PakStreamOptions)` | Opens `.<name>.<pid>-<n>.stream.tmp` beside `path`. |
| `add_blob(id, type_path, manifest_path, bytes)` | Adds an entry from memory. |
| `add_file(id, type_path, manifest_path, source)` | Adds an entry streamed from a file in 256 KiB blocks. |
| `add_reader(id, type_tag, manifest_row, reader, len)` | Adds `len` bytes from any `Read + Seek`. |
| `add_manifest_entry(row)` | Adds a manifest row without an entry. |
| `finish()` | Writes the TOC and header, syncs, reopens the file with `PakReader`, renames it over `path`, returns the `PakToc`. |
| `PakShardWriter::new(dir, stem, options, max_bytes)` | Writes `<stem>_000.fpak`, `<stem>_001.fpak`, …, each at most `max_bytes`. |

## Same bytes as the cook

The writer makes the same storage choices as the cook's writer:

- blobs aligned to 4096 bytes;
- lz4 in 256 KiB blocks behind a `u32` block table;
- an entry stored raw when lz4 saves less than `min_ratio`, would pass the reader's 64:1
  inflate cap, or has a block starting past 4 GiB;
- identical payloads share one blob;
- the FPAK v2 entry hash and the content hash.

Entries go into the pak in the order they are added. Manifest rows keep their add order.
Add entries in ascending id order, and manifest rows in the cook manifest's order, to get the
cook's bytes. The parity test checks this for every storage choice.

Memory stays bounded. The writer holds two 256 KiB buffers and one compressed block. For each
entry it keeps a TOC row, a manifest row and a 32-byte dedupe key. A compressed entry is read
back from the temporary file once to hash it in file order. An entry lz4 does not shrink
enough is read from its source a second time and written raw.

## Error codes

`PakStreamError::code()` returns one of these:

| Code | Meaning |
|---|---|
| `pak_write_io` | The temporary file, the destination or a source could not be read or written. |
| `pak_write_duplicate_id` | The id was already added to this pak. Nothing was written for the second add, and the writer stays usable. |
| `pak_write_source_changed` | A source had more or fewer bytes than its declared length (it changed while it was read). The entry is cut back out of the pak. |
| `pak_write_toc_encode` | The table of contents did not encode. |
| `pak_write_verify` | The finished file did not reopen as written. The temporary file is deleted and the destination is unchanged. |
| `pak_shard_entry_too_large` | One entry alone could make a shard larger than the cap. |

## Checks

```sh
cargo test -p regia_asset --lib pak_writer
cargo test -p regia_asset_pipeline --test pak_stream_writer_parity
cargo test -p regia_asset_pipeline --test pak_stream_writer_memory -- --nocapture
```

The memory test writes a pak of about 100 MiB from files on disk. It asserts the live heap
stays under 16 MiB above its starting point. It also prints the in-memory writer's peak for
the same input. On Linux x86_64 the streaming writer measured 0.79 MiB and the in-memory
writer 250 MiB.

## Agent surface

This is a library API for build tools. It adds no agent method, CLI subcommand or error code
on the wire. To check a pak the writer produced, use the existing calls:

- `assets.pak_diff` compares it with an older build's pak.
- `regia doctor --verify-paks` checks its content hash.
- A game that mounts it loads its entries through the usual `assets.*` methods.

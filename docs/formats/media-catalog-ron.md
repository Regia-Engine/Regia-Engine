# `config/media_catalog.ron` (media catalog, v1)

Spec: `docs/specs/12-assets.md` § 4a. Proposed in ADR-16868. Registered in `cargo xtask check-formats` and
`regia upgrade-project` as `media-catalog`.

The record of a project's media: which folders are watched and, for each media file under them, its path, the hash of
its bytes and its size. It outlives the files, so a file that was moved outside the editor can be found again. Commit it
with the project. `assets.media_scan` creates it; the editor keeps it up to date once it exists.

```ron
(
    format_version: 1,            // must be 1
    folders: ["assets"],          // the watched folders: `assets` or folders under it
    media: [                      // written sorted by `path`
        (
            path: "assets/props/crate.png",
            key: "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262",  // BLAKE3 of the bytes, hex
            size: 0,              // bytes
        ),
        (
            path: "assets/props/lamp.glb",
            key: "2d3adedff11b61f14c886e35afa036736dcd87a74d27b5c1510225d0f592e213",
            size: 11,
            missing: true,        // no file is there; left out when false
        ),
        // `after_loss: true` marks a present file that turned up while other media was missing;
        // left out when false.
    ],
)
```

- Paths are project relative with `/` separators. A path that is absolute, holds `..`, names a drive or a device, or is
  not under `assets/` refuses the whole file, and nothing in it is used.
- Media means images, models, audio, video, fonts and light profiles, by file extension
  (`regia_asset::media_catalog::MEDIA_EXTENSIONS`).
- A path is listed once. A list with the same path twice is refused.
- `after_loss` limits the match by name and size: a file that was in the project before the loss is not taken for the
  lost one because it has the same name and size.
- At most 64 MiB. Another `format_version` is refused with an error naming the version.
- The file has no time stamps, so two checkouts of one commit write the same bytes.
- It is an editor file: the cook does not read it and no pak carries it.

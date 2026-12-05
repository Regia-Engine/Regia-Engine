# Record the pipelines of a prepared scene

Enable `regia_render/prepare-record` and pin the matching Regia wgpu-hal in the
packaging host's root manifest. `ScenePrepareRecording::new` reports a setup error
when the backend lacks the pipeline observer. Installers can replay a record without
enabling capture.

Launch the packaging host with a `ScenePrepareRecording` resource installed before device creation. Have it spawn the map at the intended tier and call `SceneReadiness::prepare` or `prepare_with`. Poll `render.scene_ready`. For a capture of `courtyard` the response includes the following fields.

```json
{"state":"presented","map_id":"courtyard","record":{"state":"written","scene":"courtyard","path":"courtyard-low.json","pipelines":121,"error":null}}
```

The count is the number of distinct captured descriptors. While the capture waits for that map, `record.state` is `collecting`. A failed prepare, a missing shader or an output error sets it to `failed` and puts the reason in `record.error`. A host without a recorder returns `record: null`. A scene can reach `presented` while its output write fails. Atomic replacement can leave an earlier artifact at the same path, so require `record.state == "written"` from this capture before copying the file.

On the installation machine, run the following with the same cache directory, content salt and backend as the game. A successful replay writes the local cache and emits a final `ready` JSON line. Repeating the command with `--check` exits 0 for a current stamp and 2 for a stale one. A bad record exits 1. If you also pass `--profile`, choose the profile recorded by the packaging host. In a library host, `render.pipeline_warm` reports the install prepare's progress in `prepare`.

```text
regia prepare --cache-dir player-cache/pipelines --salt build-content-id --record courtyard-low.json
```

Compare the first window launch after replay with a subsequent warm launch. Read the first game-frame warm duration and watchdog message from the host log. Check `render.scene_ready` for `complete` and `presented_to_window`. Pipeline creation counts include driver cache hits.

The `boot_probe` sample can exercise both ends with its procedurally spawned map. Build it with `regia_render/prepare-record`, then run the packaging window in its own cache directory.

```text
boot_probe --exit --game --profile low --late-scene-s 1 --map-mb 1 --scene-prepare --record late-map-low.json
```

Its final `BOOT_PROBE` line reports the number of recorded pipelines, the scene's worker time and whether the first scene frame reached the window. For the installation test, point both the installer and the next window at the same fresh `REGIA_PIPELINE_CACHE_DIR`. Replay requires a backend with a persistent cache. Vulkan writes an adapter-specific pipeline cache. DX12 saves compiled shaders in the renderer's DXIL cache. Its driver can still spend time creating pipeline state at launch.

Run the headless installer from the player's desktop session. It creates no window or surface. On NVIDIA Linux, an SSH or system-service process without the player's display can receive a different Vulkan pipeline-cache UUID. Inherit the launcher's display environment and run `--check` there. The record stamp includes the driver's Vulkan cache UUID.

A Rust installer can use the same records from its launcher. Pass the game's cache location and content salt. A successful return includes the number of pipelines the installer created and whether it skipped a current stamp.

```rust,no_run
use std::path::Path;
use regia_render::prepare::{self, PrepareError, PrepareRecord, PrepareRequest};

fn install(cache: &Path, record: &Path, salt: &str) -> Result<(), PrepareError> {
    let mut request = PrepareRequest::new(cache);
    request.content_salt = salt.to_owned();
    let selected = [PrepareRecord::read(record)?];
    prepare::run_with_records(&request, &selected, |_| {})?;
    Ok(())
}
```

A launcher can call `prepare::stamp_is_current_with_records(&request, &selected)` to open a headless device and check the selected files. A running game can call `prepare::host_status_with_records(&request, &selected, &device.adapter.get_info())` after its render device has installed the pipeline cache. The live Vulkan device supplies the UUID needed to recognize a current record stamp.

# Performance budget matrix (v0.8 exit bar 4)

Status: **proposed** (ADR-10119, 2026-11-20). Written against the v0.7 line, integ-v07a
`4cf3c2caa`. The lead applies or replaces it when the owner answers hardware decision 3 ("Project question" below).

v0.8 exit bar 4 reads: every row of the agreed budget matrix is measured on its device and recorded in
`docs/perf-log.md`; misses are fixed or listed for v0.9 with numbers; no row "not measured". This file is that matrix.
It holds one row per (device, metric) cell, and more where a metric has several scenes or tiers. Each row gives:

- the **bar** and its **source**. The source is a spec section, `docs/06-testing-and-ci.md` § 4, the master plan or a
  budget file. Where no spec writes a bar, the row says **proposed ★ (ADR-10119)**, as master-plan § 5.1a marks its
  guesses. The lead or the owner may replace a ★ bar. A lane may not move one to make a row pass (AGENTS.md rule 4);
- the **command** that measures the row, or the tool gap (`G-nn`, list below) that stops it being measured;
- the **baseline**: the number, the host, and where it came from;
- the **status**, from a fixed vocabulary.

| Status | Meaning |
|---|---|
| `baseline` | Measured on the v0.7 head (`4cf3c2caa`) by this change; the command and host are in "Baseline runs" below |
| `recorded` | The newest number in `docs/perf-log.md` or `docs/evidence/`, from an earlier candidate (named in the cell). The run on a v0.8 candidate is owed |
| `owed` | Runnable today with the named command; never recorded on this device |
| `tool gap G-nn` | No command measures it yet; the gap is listed for the v08-budget-matrix-candidate work |
| `n/a: <reason>` | The metric does not apply to this device; the reason is part of the agreed scope |
| `no device` | A reference class the build machines does not own; the Bar cell keeps the class's bar and the "Project question" section has the recommended purchase |
| `not measured: no device` | The same for the macOS M1 floor (brief wording) |

`cargo test -p xtask --test budget_matrix` checks the document's shape (`xtask/src/budget_matrix.rs`). Every cell has
a row, and every row has a bar, a source, a command and a status from the table above. A farm device is never
"no device", and a class the build machines lacks is never claimed as measured. A `baseline` or `recorded` row carries its
number. Every `cargo` command in a Command cell names a real package, test, example, bench or xtask subcommand.
The check runs no command and judges no number.

**Hardware decision 3, default applied** (plan v07-to-v10 § 2.3 item H; S-17, O-11, P-08, W-23, KI-PL-001): budgets are
measured on the hardware we have. The reference classes of `docs/06` § 3 and the partner game tiers of spec 25 § 6 are
`no device` rows; none is owned. A farm device carries its own bar and does not stand in for a class. The 3080 Ti
is faster than the desktop-reference class, so its pass is not a pass of that class. The N150 is the only Very Low
promise (W-23 default: "promise on the N150 only").

## Devices

| Device id | Device | Host | Stands for | Farm |
|---|---|---|---|---|
| `n150` | the min-spec Windows laptop MiniBook X, Intel N150, Intel Graphics 8086:46d4, Windows 11 | <host> (`<build-dir>`) | Very Low / min-spec Windows laptop (W-23 default) | yes |
| `deck` | Steam Deck, SteamOS 3.8, 800p panel | <host> (`/home/deck/regia-test`, `flock /tmp/regia-deck.lock`) | Deck tier | yes |
| `pixel9pro` | TEST Pixel 9 Pro (caiman, Tensor G4, Mali-G715), Android 16 | `adb -s TESTPHONE0002L` on the workstation (wireless adb: `<lan-host>`; `flock /tmp/regia-android-TESTPHONE0002L.lock`) | Android, high end (above the `06` § 3 Android reference class) | yes |
| `mac-m5` | MacBook Air M5, 32 GB, macOS 26.6 | `ssh the test Mac` (`~/regia-pass`, `caffeinate -s -w <pid>`) | macOS, a shipping platform (ADR-8821; `crates/regia_render/src/platform/macos.rs`); informational | yes |
| `rtx5090` | RTX 5090, the build server (Threadripper 3990X, 128 threads, shared build-machine host) | lane cards idx 0/1/5 by UUID; CPU rows on the host | Showcase / Ultra (master-plan § 5.1) | yes |
| `rtx5080` | RTX 5080, the test machine (Ryzen 9 9950X3D, 32 threads; Gen5 x8 link) | <host>, `~/bin/rig-slot.sh --card the test machine` | Desktop High reference, NVIDIA (spec 27 § 2.5) | yes |
| `rtx3080ti` | RTX 3080 Ti, Windows a test machine | <lan-host> (`<build-dir>`, `<build-dir>`) | Nearest owned card to the partner game mid tier; Windows native | yes |
| `gtx1080` | GTX 1080 (Pascal), a test machine | <host> (no builds, prebuilt binaries only) | Old desktop, below the partner game floor | yes |
| `arc` | Intel Arc Pro B65, the build server | the build server, pregate card (lead's runs) | Intel desktop | yes |
| `rx7900` | RX 7900 XTX (RADV), the workstation | maintainers' desktop: coordinated window only, no builds | Desktop High reference, AMD (spec 27 § 2.5) | yes |
| `m1` | Apple M1, 8 GB | none | macOS budget floor (`06` § 3) | no device |
| `desktop-ref` | 8-core CPU (Ryzen 7 5700X class), RTX 3060 / RX 6600 class, 16 GB | none | Desktop reference (`06` § 3-4) | no device |
| `igpu-8gb` | 4-core laptop, integrated GPU (Iris Xe / Radeon 680M class), 8 GB shared | none | Desktop Low (`06` § 3); W-23, KI-PL-001 | no device |
| `partner-floor` | RTX 3060 Ti / RX 6700 XT class | none | A partner game floor tier (spec 25 § 6, spec 26 § 4) | no device |
| `partner-mid` | RTX 4070 / RX 7800 XT class | none | A partner game mid tier (spec 25 § 6, spec 26 § 4) | no device |
| `android-ref-adreno` | Snapdragon 865/888 class (Adreno 650/660), 6-8 GB | none | Android reference (`06` § 3), the Adreno side | no device |
| `android-pixel6` | Pixel 6 class (Tensor G1, Mali-G78) | none (left the build machines 11-06) | Android floor named by plan item H | no device |
| `android-low-adreno` | Snapdragon 680 class (Adreno 610) | none | Android low (`06` § 3) | no device |
| `android-low-mali` | Helio G85 class (Mali-G52) | none | Android low (`06` § 3) | no device |

## Metrics

| Metric id | Metric | Unit |
|---|---|---|
| `frame` | Frame time per scene and tier: p50 / p99 (on Android the frame's work, ADR-4947; presented interval as its own row) | ms |
| `first-frame` | Cold start to the first interactive frame (shipping build); on Android also the first start after install | s |
| `memory` | Process memory of the sample: peak RSS (desktop, Deck, Mac) or PSS (Android) | MB |
| `load` | Level load of the sample level, plus the CPU cooked-load micro row and the teleport fill where recorded | s / ms |
| `ai-tick` | AI-on scale soak whole tick, 900 units, 60 Hz (ADR-8561): p50 / p99 | ms |
| `net-tick` | Net tick: the dedicated server tick per client tier on server hosts (spec 120 § 15.2); client-side net cost (500 interpolated proxies, spec 74 § 14) on client devices | ms |
| `input-latency` | Input sample to the present of the first frame that used it, on the device's display | ms |

## Matrix

### the min-spec Windows laptop (`n150`)

| Row | Device | Metric | Scene / tier | Bar | Source | Command | Baseline | Status |
|---|---|---|---|---|---|---|---|---|
| `n150.frame.verylow` | `n150` | `frame` | forest demo (= min-spec scene), Auto = Very Low, Vulkan, 930x1096 | p99 ≤ 33.3 ms (30 fps) ★ | W-23 default; ADR-7882 | `showcase.exe --demo content\scene` + `play.hitch_report {seconds 20, warmup_s 5}` (G-06: hand script, not in `windows-pass`) | 23.8 / 25.7 ms (Vulkan); DX12 20.0 / 41.0 ms (50 Hz vsync snap): work item v051-auto-quality-minspec, 2026-11-15 | recorded |
| `n150.frame.mobile_low` | `n150` | `frame` | showcase Mobile Low 1280x720, Vulkan, 60 s | p99 ≤ 33.3 ms ★ (same promise; Very Low is the shipped default) | W-23 default | `cargo xtask windows-pass` (N150 min-spec row) | p50 59.5 / p99 61.1 ms: v0.5.0-rc5, 2026-11-14 (miss: Very Low is the tier that holds 30 fps). N150 v0.9: re-measured 2026-12-07 in the signed-in desktop session (perf-log round, ADR-14061): `play.hitch_report {seconds 60, warmup_s 5}` over the agent, 9 runs, p99 62.0-63.0 ms (median 62.4 ms), p50 60.4-60.7 ms, GPU-bound in every run (GPU p50 60.0-60.2 ms; terrain forward 47.5 ms of it at render scale 0.7); the command stands; verdict: owner row (old 61.1 ms p99, new 62.4 ms p99) | recorded |
| `n150.first-frame` | `n150` | `first-frame` | showcase, warm caches; first cold present | ≤ 3 s | `06` § 4 | `cargo xtask windows-pass` (showcase quits row, `hello` time) | hello 0.51-2.22 s (rc5); last cold first present 48.4 s (v0.2.15, 2026-11-06). N150 v0.9: re-measured 2026-12-07 in the signed-in desktop session at 1280x720 (perf-log round, ADR-14061; the 6.74 s driver-warm of the ADR-10863 round came from windows in an ssh session): first present 53.15 s driver-cold (the new binary's first start) and 4.21 s median driver-warm (3.95-4.37 s, 6 runs), `device` at 1.16-1.37 s; the dominant phase is the first scene frame (2.8-3.1 s after `boot_background_idle`), whose encode runs beside the boot warm building the same pipeline set; `REGIA_BOOT_WARM_HOLD=1` presents the clear colour at 1.4-1.5 s and the scene at 5.7-5.9 s, so it is not a fix; the command stands; verdict: owner row (old 48.4 s cold, 6.74 s warm; new 53.15 s cold, 4.21 s warm) | recorded |
| `n150.memory` | `n150` | `memory` | showcase Mobile Low 1280x720 | ≤ 1.5 GB peak RSS | `06` § 4 | `cargo xtask windows-pass` | peak working set 892 MB (Mobile Low), 920 MB (Desktop Low): rc5 | recorded |
| `n150.load.sample_level` | `n150` | `load` | sample level | ≤ 1.5 s | `06` § 4 | `cargo xtask level-load --runs 7` | - | owed |
| `n150.ai-tick` | `n150` | `ai-tick` | 900 units, `--clock wall`, on AC | p99 ≤ 8.3 ms (device line) | ADR-8561 (`PASS_LINE_DEVICE_NS`) | `cargo build --release --target x86_64-pc-windows-gnu -p regia_detsim --example scale_soak`, then `scale_soak.exe --ai --verify --clock wall --pass-line-ns 8300000` | p50 5.33 / p99 12.72 ms, over (miss; the p90 12.37 ms is the sustained power limit, as in ADR-8561's run: p50 5.29 / p99 12.62 on 11-18); oracle ok, hash `f57d2a2a3876beb8`; on AC, CPU load 5 %: 2026-11-20. PO-155 v0.9: not re-measured: the N150 is offline (decision 11-28; `No route to host` at 07:4x 2026-12-01); the command stands; verdict: owner row (old 12.62 / 12.72 ms, new: owed until the N150 is back) | baseline |
| `n150.net-tick.client` | `n150` | `net-tick` | 500 interpolated proxies | mean ≤ 0.3 ms | spec 74 § 14 | `cargo build --release --target x86_64-pc-windows-gnu -p regia_net --example net_interp_bench`, run the exe | mean 0.087 / worst 0.192 ms: 2026-11-20 | baseline |
| `n150.input-latency` | `n150` | `input-latency` | showcase Very Low, 50 Hz panel | ≤ 2 display intervals ★ | proposed ★ (ADR-10119), from the frame pipelining round (perf-log 2026-11-05: 1.0 interval inline, 2.0 with the rendezvous render thread) | G-02 | - | tool gap G-02 |

### Steam Deck (`deck`)

| Row | Device | Metric | Scene / tier | Bar | Source | Command | Baseline | Status |
|---|---|---|---|---|---|---|---|---|
| `deck.frame.showcase_40` | `deck` | `frame` | showcase `Deck` preset, 800p, 40 fps cap | p99 ≤ 25 ms ★ | spec 27 § 2.5 | `cargo xtask dist --target deck`, then `docs/evidence/deck/2026-11-14-v050rc5/deck-pass.sh` (G-04) | p50 25.0 / p99 25.2 ms, 0 hitches; forest demo worst p99 27.5 ms: v050rc5, 2026-11-14 (miss by 0.2 ms; demo 2.5 ms). PO-155 v0.9: 2026-12-01, base `4501beb2e0` (the build server release build, glibc 2.39 symbols), same Deck, SteamOS 3.8.16, on AC, load 0.1, Desktop Mode, nothing else running; `deck-pass.sh showcase 40` (the v050rc5 script, `SECS=300 WARM=20`) twice in separate sessions under `flock /tmp/regia-deck.lock`, read with its `summarize.py`: p50 / p95 / p99 / max 25.1 / 25.1 / 25.2 / 25.4 and 25.0 / 25.1 / 25.2 / 26.0 ms, 40.0 fps, 0 hitches, GPU 15.4 ms, CPU 5.7-5.8 ms. All 60 ten-second windows have p99 25.10-25.25 ms: present pacing at the 25 ms cap, not frame cost; verdict: owner row (old 25.2 ms, new 25.2 ms) | recorded |
| `deck.frame.chase` | `deck` | `frame` | A partner game chase, High, 800p | p99 ≤ 23 ms ★ | master-plan § 5.1a | `vfx_lab --deck-check` from `cargo xtask dist --target deck` (a partner game chase needs partner content; the arena probe is the engine-only stand-in) | arena probe p50 13.40-13.94 / p99 18.01-18.15 ms: v050rc5 | recorded |
| `deck.first-frame` | `deck` | `first-frame` | showcase, cold pipeline cache | ≤ 3 s warm (`06` § 4); ≤ 12 s cold ★ | `06` § 4; master-plan § 5.1a | `docs/evidence/deck/2026-11-14-v050rc5/deck-run.sh` (G-04) | 16.5 s cold (v047, 2026-11-10); demo RC 41 s cold, 10.8 s warm. Deck v0.9: 2026-12-02, same Deck, SteamOS 3.8.16, on AC, Desktop Mode, under `flock /tmp/regia-deck.lock`; `boot: first_present` of the showcase sessions of `deck-pass.sh memory`, each started from empty engine and Mesa caches (cold, `SteamDeck=1`) and then again with them (warm). Base `4501beb2e0` and head `d387b3c212` run alternately: base cold 8.69 / 9.11 / 9.02 s, warm 1.89 / 1.96 / 1.88 s; head cold 12.34 / 12.43 / 11.49 / 12.34 s, warm 1.99 / 2.06 / 1.88 / 2.00 s. Warm meets 3 s in every run; cold meets 12 s at the base but misses it at head in 3 of 4 runs. The cold pipeline compile grew from 93.6-95.7 s to 120.0-125.6 s on the creating threads for the same 128-132 pipelines. The cause is not isolated: the base is `4501beb2e0`, not the lane's parent, so the change carries every merge between the two builds, and it is consistent with the merged shader work or with allocator contention during the compile (the base with `MALLOC_ARENA_MAX=2` gave an 11.93 s first present and a 117.3 s compile). The heap release (ADR-12485) runs after the compile summary and after the first present, so it is not in that time. The demo RC figures are the forest demo, another scene; verdict: owner row (old 16.5 s cold; new 11.49-12.43 s cold at head, 8.69-9.11 s at base; warm 1.88-2.06 s) | recorded |
| `deck.memory` | `deck` | `memory` | showcase `Deck` preset, each cap | ≤ 1.5 GB RSS (`06` § 4); VRAM ≤ 6.0 GB ★ shared | `06` § 4; master-plan § 5.1a | `docs/evidence/deck/2026-11-14-v050rc5/deck-pass.sh` (G-04) | RSS 319-336 MB; 342 MB RAM / 249 MB VRAM: v050rc5. Deck v0.9: 2026-12-02, same Deck, SteamOS 3.8.16, Desktop Mode, nothing else running, under `flock /tmp/regia-deck.lock`; `deck-pass.sh memory` (the v050rc5 method, `MEM_SECS=45`) started from empty engine and Mesa caches (the first launch after install; the v050rc5 number was a warm start). Base `4501beb2e0`: the first (Steam) session held VmRSS 1629 MB after the pipeline warm (1551 MB with `MALLOC_ARENA_MAX=2`), the warm desktop session 320-363 MB: a miss. The driver's freed shader-compile heap stayed mapped; head `d387b3c212` returns it after the warm drains (ADR-12485): first session 565 / 498 / 609 / 606 MB in four passes (`heap released after pipeline warm: RSS 2114 MB -> 573 MB`; 1814 -> 505, 2097 -> 620, 2062 -> 616 MB), warm session 322-329 MB; base again in the same alternation: first session 1827 / 1781 MB; VRAM 797 MiB, GTT 688-715 MiB. The compile burst's peak is VmHWM 1.93-2.12 GB at head, 1.73-1.85 GB at base on the default arenas (1586 and 1861 MB on the `MALLOC_ARENA_MAX=2` and gdb passes). The matrix's memory metric is peak RSS, so the settled improvement does not close the 1.5 GB bar (ADR-13266); verdict: owner row (old RSS 319-336 MB from a warm start; new cold peak 1.93-2.12 GB, settled cold RSS 498-609 MB; `deck-pass.sh memory` from empty caches, head build) | recorded |
| `deck.load.sample_level` | `deck` | `load` | sample level | ≤ 1.5 s | `06` § 4 | `cargo xtask level-load --runs 7` | - | owed |
| `deck.load.teleport_fill` | `deck` | `load` | 2 km teleport, full resolution | ≤ 2.0 s ★, 0 frames > 33 ms ★ | master-plan § 5.1a | `cargo xtask stream-bench` | 1.541-1.558 s (fill met; frames over 33 ms missed): v0.2.17, 2026-11-07. Deck v0.9: 2026-12-02, head `d387b3c212`, same Deck under `flock /tmp/regia-deck.lock`; `deck-pass.sh streambench` (`RUNS=2`, the `teleport_bench` of `stream_world`'s acceptance test at 1280x800, `SteamDeck=1`, bound off and on): fill 1.699-1.813 s, 54-55 fill frames, 26-29 over 33 ms, worst 51.6-53.7 ms, 0 over 66 ms, 116 loads, 0 holes, 0 residency timeouts. The stream's apply and plan are 6.3 % of the fill's time and the slowest frames issue no load; 8-9 of the 60 settled frames before the teleport are already over 33 ms (settled mean 21.2-22.3 ms), so the slow frames are the headless bench's render cost, not the stream; verdict: owner row (old 23-24 frames over 33 ms, worst 46.6-47.7 ms; new 26-29, worst 51.6-53.7 ms; fill met, old 1.541-1.558 s, new 1.699-1.813 s) | recorded |
| `deck.ai-tick` | `deck` | `ai-tick` | 900 units, thread CPU clock | p99 ≤ 8.3 ms | ADR-8561 | `cargo build --release -p regia_detsim --example scale_soak`, copy to the Deck, `scale_soak --ai --verify --pass-line-ns 8300000` | p50 6.52 / p99 6.77 ms, inside (1.5 ms margin); oracle ok, hash `f57d2a2a3876beb8`; Deck load 0.4, on AC: 2026-11-20 | baseline |
| `deck.net-tick.client` | `deck` | `net-tick` | 500 interpolated proxies | mean ≤ 0.3 ms | spec 74 § 14 | `cargo build --release -p regia_net --example net_interp_bench`, run on the Deck | mean 0.090 / worst 0.143 ms: 2026-11-20 | baseline |
| `deck.input-latency` | `deck` | `input-latency` | showcase `Deck` preset, 40 fps cap | ≤ 2 display intervals ★ | proposed ★ (ADR-10119) | G-02 | - | tool gap G-02 |

### TEST Pixel 9 Pro (`pixel9pro`)

| Row | Device | Metric | Scene / tier | Bar | Source | Command | Baseline | Status |
|---|---|---|---|---|---|---|---|---|
| `pixel9pro.frame.mobile_high` | `pixel9pro` | `frame` | `samples/arena`, Mobile High, frame work | p99 ≤ 16.6 ms | `06` § 4; `budgets/android-reference.ron` | `cargo xtask android-pass --package com.regiaengine.samples.arena --project samples/arena --device TESTPHONE0002L --budgets budgets/android-reference.ron --cycles 50 --rotations 10 --thermal-minutes 10 --start-runs 3 --uninstall` | work p99 12.73 / 12.76 / 12.87 ms (three runs): integ-v050rc5, 2026-11-14. Pixel v0.9: phone TESTPHONE0002L over wireless adb at <lan-host> (Android 16, on AC, battery 75 %), base `4501beb2e0ecb70cf87d4d5220f71128138f9e34` (integ-v09a; arena APK as the PO-155 v0.9 note of `pixel9pro.first-frame.after_install`, fat-LTO shipping lib), five sessions of the Mobile High window under `flock /tmp/regia-android-TESTPHONE0002L.lock`, 2026-12-02: work p99 12.53 / 12.35 / 11.98 / 11.72 / 12.43 ms; old 12.73; verdict: closed by `cargo xtask android-pass --package com.regiaengine.samples.arena --project samples/arena --device <lan-host> --apk <arena APK> --budgets budgets/android-reference.ron --cycles 0 --rotations 0 --start-runs 0 --thermal-minutes 0 --uninstall` x5 | recorded |
| `pixel9pro.frame.presented` | `pixel9pro` | `frame` | arena, Mobile High, presented interval | p99 ≤ 1.05 × refresh interval | `06` § 4 (ADR-4947) | `cargo xtask android-pass` (as above) | `presented_p99` 1.011 / 1.009 / 1.007: rc5. Pixel v0.9: phone TESTPHONE0002L over wireless adb at <lan-host> (Android 16, on AC, battery 75 %), base `4501beb2e0ecb70cf87d4d5220f71128138f9e34` (integ-v09a; arena APK as the PO-155 v0.9 note of `pixel9pro.first-frame.after_install`, fat-LTO shipping lib), five sessions of the Mobile High window under `flock /tmp/regia-android-TESTPHONE0002L.lock`, 2026-12-02: `presented_p99` 1.054 / 1.037 / 1.045 / 1.039 / 1.061 (over in 2 of 5); old 1.011; frames that start on the vsync tick wait 9-15 ms in swapchain acquire on slow compositor cycles (ADR-12531). With the start offset tuner (arena APK of the lane code at `add6f1e82ecf664c91a4b17f39ba88dc0748cc1b` built the same way, APK sha256 `002b2c02...`), five sessions the same day: `presented_p99` 1.019 / 1.020 / 1.010 / 1.010 / 1.013 (pass in 5 of 5, tuned offset 3-4 ms, late starts 0.28-1.24 %); verdict: closed by `cargo xtask android-pass --package com.regiaengine.samples.arena --project samples/arena --device <lan-host> --apk <arena APK> --budgets budgets/android-reference.ron --cycles 0 --rotations 0 --start-runs 0 --thermal-minutes 0 --uninstall` x5 | recorded |
| `pixel9pro.first-frame.cold` | `pixel9pro` | `first-frame` | arena, cold start (median of 3) | ≤ 5 s | `06` § 4 | `cargo xtask android-pass` (`--start-runs 3`) | 2.04-2.13 s: rc5 | recorded |
| `pixel9pro.first-frame.after_install` | `pixel9pro` | `first-frame` | arena, first start after install | ≤ 5 s | `06` § 4; P-08 | `cargo xtask android-pass` (as above) | 4811 / 5702 / 4663 ms: rc5 (over in 1 of 3 runs, P-08 known issue). PO-155 v0.9: 2026-12-01, base `4501beb2e0`, TEST Pixel 9 Pro TESTPHONE0002L (Android 16, on AC, battery 76 %, thermal status 0), arena APK = debug-profile `regia package --platform android --abi arm64-v8a --project samples/arena` with the stripped shipping lib of `cargo ndk -t arm64-v8a -P 29 build --locked --profile shipping -p arena_android` (the test machine), three fresh installs under `flock /tmp/regia-android-TESTPHONE0002L.lock` with `firststart.py` (the PO-414 script: uninstall, install, `am start`, ActivityManager START to `first frame presented after resume` and to `boot: first_game_frame`): 1502 / 1471 / 1461 ms to the first presented frame, 1501 / 1470 / 1461 ms to the first scene frame, 43-44 pipelines created; all three under 5 s (v0.8 PO-414 read 1536 / 1467 / 1440 ms); verdict: closed by `python3 -I firststart.py <tag> <apk> <out>` x3 (<scratch>) | recorded |
| `pixel9pro.memory` | `pixel9pro` | `memory` | arena, Mobile High | ≤ 700 MB PSS | `06` § 4; `budgets/android-reference.ron` | `cargo xtask android-pass` (as above) | 625.56 / 657.96 / 659.44 MB (40 MB margin; P-08 asks for the margin): rc5. Pixel v0.9: phone TESTPHONE0002L over wireless adb at <lan-host> (Android 16, on AC, battery 75 %), base `4501beb2e0ecb70cf87d4d5220f71128138f9e34` (integ-v09a; arena APK as the PO-155 v0.9 note of `pixel9pro.first-frame.after_install`, fat-LTO shipping lib), five sessions of the Mobile High window under `flock /tmp/regia-android-TESTPHONE0002L.lock`, 2026-12-02: 671.67 / 678.12 / 646.76 / 638.88 / 624.23 MB PSS (22-76 MB margin); old 659.44; verdict: closed by `cargo xtask android-pass --package com.regiaengine.samples.arena --project samples/arena --device <lan-host> --apk <arena APK> --budgets budgets/android-reference.ron --cycles 0 --rotations 0 --start-runs 0 --thermal-minutes 0 --uninstall` x5 | recorded |
| `pixel9pro.load.sample_level` | `pixel9pro` | `load` | sample level | ≤ 4 s | `06` § 4 (`level_load_ms: None` in `budgets/android-reference.ron`) | `cargo xtask level-load --runs 7` | - | owed |
| `pixel9pro.ai-tick` | `pixel9pro` | `ai-tick` | 900 units, thread CPU clock | p99 ≤ 8.3 ms | ADR-8561 | `cargo ndk -t arm64-v8a --platform 30 build --release -p regia_detsim --example scale_soak`, `adb -s TESTPHONE0001H push` to `/data/local/tmp`, `scale_soak --ai --verify --pass-line-ns 8300000` | p50 2.93 / p99 3.05 ms, inside; oracle ok, hash `f57d2a2a3876beb8`; USB powered, thermal status 0 (ADR-8561 on 11-18: 2.90 / 3.01): 2026-11-20 | baseline |
| `pixel9pro.net-tick.client` | `pixel9pro` | `net-tick` | 500 interpolated proxies | mean ≤ 0.3 ms | spec 74 § 14 | `cargo ndk -t arm64-v8a --platform 30 build --release -p regia_net --example net_interp_bench`, push and run as above | mean 0.185 / worst 1.083 ms: 2026-11-20 | baseline |
| `pixel9pro.input-latency` | `pixel9pro` | `input-latency` | arena, Mobile High, 120 Hz panel | ≤ 2 display intervals ★ | proposed ★ (ADR-10119) | G-02 (the swapchain wait of the A13 round, perf-log 2026-11-11, is not this metric) | - | tool gap G-02 |

### MacBook Air M5 (`mac-m5`)

| Row | Device | Metric | Scene / tier | Bar | Source | Command | Baseline | Status |
|---|---|---|---|---|---|---|---|---|
| `mac-m5.frame.bench_high` | `mac-m5` | `frame` | `regia bench` atrium, 1920x1080, High, headless | none: informational (master-plan § 5.1); trend only | master-plan § 5.1 macOS row | `cargo build --locked --release -p regia_cli`, then `regia bench atrium --size 1920x1080 --json` (G-03) | fps p50 22.9, wall p95 49.87 ms: integ-v050rc5, 2026-11-14 | recorded |
| `mac-m5.frame.window_low` | `mac-m5` | `frame` | showcase Desktop Low, windowed | none: informational | master-plan § 5.1 | showcase windowed rows of the macOS pass (G-03; needs an unlocked console) | 16.75 / 17.13 / 17.25 / 17.43 ms: v048, 2026-11-11 | recorded |
| `mac-m5.first-frame` | `mac-m5` | `first-frame` | editor launch to agent ready (no game-shell row yet) | ≤ 3 s (`06` § 4, informational on macOS) | `06` § 4 | macOS pass (G-03) | 1685 ms cold, 334 / 324 ms warm: rc5 | recorded |
| `mac-m5.memory` | `mac-m5` | `memory` | macOS pass memory row | ≤ 1.5 GB RSS (informational) | `06` § 4 | macOS pass (G-03) | `rss_bytes` 165,838,848 (158 MiB): rc5 | recorded |
| `mac-m5.load.sample_level` | `mac-m5` | `load` | sample level | ≤ 1.5 s (informational) | `06` § 4 | `cargo xtask level-load --runs 7` | - | owed |
| `mac-m5.ai-tick` | `mac-m5` | `ai-tick` | 900 units, thread CPU clock | p99 ≤ 8.3 ms | ADR-8561 | `cargo run --release -p regia_detsim --example scale_soak -- --ai --verify --pass-line-ns 8300000` | p50 3.56 / p99 4.54 ms, inside; oracle ok, hash `f57d2a2a3876beb8`; Mac load 13-15 (another change building): 2026-11-20 | baseline |
| `mac-m5.net-tick.client` | `mac-m5` | `net-tick` | 500 interpolated proxies | mean ≤ 0.3 ms | spec 74 § 14 | `cargo run --release -p regia_net --example net_interp_bench` | mean 0.068 / worst 0.163 ms (600 frames): 2026-11-20 | baseline |
| `mac-m5.input-latency` | `mac-m5` | `input-latency` | showcase, built-in display | ≤ 2 display intervals ★ | proposed ★ (ADR-10119) | G-02 | - | tool gap G-02 |

### RTX 5090, the build server (`rtx5090`)

| Row | Device | Metric | Scene / tier | Bar | Source | Command | Baseline | Status |
|---|---|---|---|---|---|---|---|---|
| `rtx5090.frame.showcase_ultra_4k` | `rtx5090` | `frame` | showcase table, Ultra, 3840x2160 | p99 ≤ 16.7 ms ★ (4K60) | master-plan § 5.1 ("4K60 measured"); spec 27 § 2.5 | `cargo xtask showcase-table --tiers ultra --size 3840x2160` on an exclusive card | only 1440p recorded: Ultra p50/p99 worst view 17.14 / 72.26 ms at load 230-255 (rc5, "pass/fail evidence, not card numbers") | owed |
| `rtx5090.frame.sweep_high` | `rtx5090` | `frame` | player sweep replay, `high` profile, 1440p | p99 ≤ 5.5 ms ★ (Desktop High; no Showcase bar at 1440p) | spec 27 § 2.5 | `cargo xtask nightly-sweep --replay-seconds 60` | p50 / p95 / p99 8.12 / 12.91 / 16.10 ms, card idx 0, host load 230-255: rc5, 2026-11-14 (miss; loaded host) | recorded |
| `rtx5090.first-frame` | `rtx5090` | `first-frame` | player sweep cold first launch | ≤ 3 s | `06` § 4 | `cargo xtask nightly-sweep` (cold row) | - (the rc5 round records pass/fail only) | owed |
| `rtx5090.memory` | `rtx5090` | `memory` | `samples/sim_bridge` soak | ≤ 1.5 GB peak RSS | `06` § 4; `budgets/default.ron` | `cargo xtask soak` | A partner game chase RSS 1.41 GiB (High and Ultra): 2026-11-02 | recorded |
| `rtx5090.load.level_10k_cooked` | `rtx5090` | `load` | 10k-entity cooked level, CPU (host 3990X) | ≤ 50 ms | spec 14 A2; `docs/perf/budgets.ron` | `cargo xtask perf-budgets --filter level_10k` | 116.24 ms at build-machine load (miss): 2026-11-05 | recorded |
| `rtx5090.load.teleport_fill` | `rtx5090` | `load` | 2 km teleport | ≤ 2.0 s ★ | master-plan § 5.1a | `cargo xtask stream-bench` | 1.455-2.624 s: 2026-11-03 | recorded |
| `rtx5090.ai-tick` | `rtx5090` | `ai-tick` | 900 units, host CPU (3990X) | p99 ≤ 4.0 ms (host line) | ADR-8561 (`PASS_LINE_HOST_NS`) | `cargo run --release -p regia_detsim --example scale_soak -- --ai --verify` | p50 6.66 / p99 7.98 ms at host load about 290: `docs/evidence/det-scale-soak-ai/the build server-default.json`, 2026-11-18 (an idle-host run is owed) | recorded |
| `rtx5090.net-tick.server` | `rtx5090` | `net-tick` | dedicated server, 40 / 64 / 128 clients | p99 ≤ 8.333 / 11.111 / 16.666 ms | spec 120 § 15.2 | `cargo test --release -p regia_net_soak --test scale -- --ignored --nocapture --test-threads=1 scale_tick_p99_tiers` | - (needs a quiet host: the build server ran at load 450+ on 11-20) | owed |
| `rtx5090.input-latency` | `rtx5090` | `input-latency` | showcase, a real display | ≤ 2 display intervals ★ | proposed ★ (ADR-10119) | G-02 | - | tool gap G-02 |
| `rtx5090.first-frame.editor_cold` | `rtx5090` | `first-frame` | `regia-editor` launch to its first viewport picture, cold engine and NVIDIA pipeline caches, `third_person` template, Xvfb 1920x1080 | ≤ 15 s ★ | proposed ★ (ADR-10800): regression bar between the measured high and the base | `docs/evidence/perf/startup-load-20261125/ab-editor.sh` (release `regia-editor`, card idx 5) | 13.03 s median (9.72-14.49, 5 runs; base 25.64-46.90 s, median 40.19 s) at host load 100-130: 2026-11-25 | recorded |
| `rtx5090.first-frame.editor_cold_ui_frame` | `rtx5090` | `first-frame` | `regia-editor` longest UI frame of a cold launch (the first viewport frame), same project and caches as `editor_cold` | ≤ 20 s | proposed (ADR-10800): regression bar between the measured high and the base | `docs/evidence/perf/startup-load-20261125/ab-editor.sh` (`longest_ms`) | 12.37 s median (9.12-12.79, 5 runs; base 25.77-46.78 s, median 39.13 s) at host load 100-130: 2026-11-25 | recorded |
| `rtx5090.first-frame.showcase_cold` | `rtx5090` | `first-frame` | showcase example scene 1920x1080, cold engine and NVIDIA pipeline caches, `first_present` (the ≤ 3 s product bar stays on `rtx5090.first-frame`) | ≤ 45 s | proposed (ADR-10800): regression bar between the measured high and the base | `docs/evidence/perf/startup-load-20261125/ab-showcase2.sh` (release `showcase`, card idx 5) | 26.2 s median (21.1-37.9, 3 runs; base 53.1-94.6 s, median 57.3 s in the same interleaved round) at host load 74-114: 2026-11-25 | recorded |
| `rtx5090.first-frame.showcase_warm` | `rtx5090` | `first-frame` | showcase example scene 1920x1080, warm caches, `first_present` (the ≤ 3 s product bar stays on `rtx5090.first-frame`) | ≤ 4.6 s | proposed (ADR-10800): regression bar between the measured high and the base | `docs/evidence/perf/startup-load-20261125/ab-showcase2.sh` | 3.49-4.08 s (2 runs; base 5.13-5.31 s in the same interleaved round, 2 runs) at host load 96-105: 2026-11-25 | recorded |

### RTX 5080, the test machine (`rtx5080`)

| Row | Device | Metric | Scene / tier | Bar | Source | Command | Baseline | Status |
|---|---|---|---|---|---|---|---|---|
| `rtx5080.frame.sweep_high` | `rtx5080` | `frame` | player sweep replay, `high` profile, 1440p | p99 ≤ 5.5 ms ★ | spec 27 § 2.5 | `cargo xtask nightly-sweep --replay-seconds 60` | p50 / p95 / p99 9.55 / 12.75 / 15.81 ms, load 44-49: rc4, 2026-11-13 (miss). PO-155 v0.9: not re-measured: the sweep replays external replay content (`--content`), which no build host holds; verdict: owner row (old 15.81 ms, new: owed to a run with the content) | recorded |
| `rtx5080.frame.showcase_high` | `rtx5080` | `frame` | showcase table, High, 2560x1440, worst view | p99 ≤ 5.5 ms ★ | spec 27 § 2.5 | `cargo xtask showcase-table --tiers high --size 2560x1440` | High p50 / p99 17.26 / 32.50 ms (load 44-49, rc4); cleaner Ultra 11.50 / 14.18 ms at load 10 (rc2). PO-155 v0.9: 2026-12-01, base `4501beb2e0`, the test machine release build, `xtask showcase-table --tiers high --size 2560x1440` under `rig-slot.sh --card the test machine`, NVIDIA 620.73.04, Gen5 x8, two passes at host load 72-81 on 32 threads. p50 / p99 per view (overview, approach, mid, low) pass 1 39.96 / 69.38, 36.42 / 63.27, 38.65 / 72.32, 42.25 / 77.97 ms; pass 2 50.01 / 85.95, 41.02 / 82.65, 55.19 / 103.68, 44.45 / 84.75 ms. Wall time with readback on a loaded host, so the numbers track host load (v0.8 owed-runs-cards-2 read 29.99-38.84 at load 39-62), not the card; a quiet-host run is still owed; verdict: owner row (old 32.50 ms, new 63.27-103.68 ms at load 72-81) | recorded |
| `rtx5080.frame.showcase_1080` | `rtx5080` | `frame` | showcase table, High, 1920x1080 | p99 ≤ 3.5 ms ★ | spec 27 § 2.5 | `cargo xtask showcase-table --tiers high --size 1920x1080` | - | owed |
| `rtx5080.first-frame` | `rtx5080` | `first-frame` | player sweep cold first launch | ≤ 3 s | `06` § 4 | `cargo xtask nightly-sweep` (cold row) | - | owed |
| `rtx5080.memory` | `rtx5080` | `memory` | `samples/sim_bridge` soak | ≤ 1.5 GB peak RSS | `06` § 4; `budgets/default.ron` | `cargo build --release -p sim_bridge`, then `cargo xtask soak --exe target/release/sim_bridge --minutes 3 --project-dir samples/sim_bridge --input budgets/sim_bridge-soak.input.ron` (no extra `--env`: the soak hands the app its project, assets and agent folder, ADR-10933; headless on Linux needs Xvfb) | peak RSS 702.3 MB (run 1, the pipeline cache was rebuilt) and 597.2 MB (run 2), inside; connected in 0.27 / 0.45 s; release build of v08-po-agent-endpoint-bare under Xvfb, `rig-slot.sh --card the test machine`: 2026-11-26. The sessions fail other budgets this row does not own: `frame_p99_ms` 35.1 / 34.2 ms (Xvfb presents through the CPU) and 3 warnings, all from the headless host (no audio device, XSETTINGS, XRandR 0 mm) | recorded |
| `rtx5080.load.level_10k_cooked` | `rtx5080` | `load` | 10k-entity cooked level, CPU (host 9950X3D) | ≤ 50 ms | spec 14 A2; `docs/perf/budgets.ron` | `cargo xtask perf-budgets --filter level_10k` | - | owed |
| `rtx5080.ai-tick` | `rtx5080` | `ai-tick` | 900 units, host CPU (9950X3D) | p99 ≤ 4.0 ms (host line) | ADR-8561 | `cargo run --release -p regia_detsim --example scale_soak -- --ai --verify` | p50 3.33 / p99 3.80 ms, inside; oracle ok, hash `f57d2a2a3876beb8`; rig load 41-44 on 32 threads (oversubscribed): 2026-11-20 | baseline |
| `rtx5080.net-tick.server` | `rtx5080` | `net-tick` | dedicated server, 40 / 64 / 128 clients | p99 ≤ 8.333 / 11.111 / 16.666 ms | spec 120 § 15.2 | `cargo test --release -p regia_net_soak --test scale -- --ignored --nocapture --test-threads=1 scale_tick_p99_tiers` | p99 0.587 / 0.885 / 6.605 ms, all inside; rig load 35-40: 2026-11-20 | baseline |
| `rtx5080.net-tick.client` | `rtx5080` | `net-tick` | 500 interpolated proxies | mean ≤ 0.3 ms | spec 74 § 14 | `cargo run --release -p regia_net --example net_interp_bench` | mean 0.112 / worst 3.270 ms (worst is one frame at rig load 44): 2026-11-20 | baseline |
| `rtx5080.input-latency` | `rtx5080` | `input-latency` | showcase, a real display | ≤ 2 display intervals ★ | proposed ★ (ADR-10119) | G-02 | - | tool gap G-02 |

### RTX 3080 Ti, Windows (`rtx3080ti`)

| Row | Device | Metric | Scene / tier | Bar | Source | Command | Baseline | Status |
|---|---|---|---|---|---|---|---|---|
| `rtx3080ti.frame.showcase_high` | `rtx3080ti` | `frame` | showcase table, High, 2560x1440 | p99 ≤ 10.5 ms ★ (a partner game mid tier; the 3080 Ti is the nearest owned card, not the class) | master-plan § 5.1a | `cargo xtask showcase-table --tiers high --size 2560x1440` (Windows build) | Linux Desktop High 1440p `frame_ms` 11.56 ms: v0.2.4, 2026-10-28 | recorded |
| `rtx3080ti.frame.deck_check` | `rtx3080ti` | `frame` | `vfx_lab --deck-check`, Vulkan and DX12, 60 Hz | p99 ≤ 1.05 × 16.67 ms ★ (holds the vsync slot) | proposed ★ (ADR-10119), the presented rule of `06` § 4 (ADR-4947) | `cargo xtask windows-pass` | Vulkan p50 16.75 / p99 17.13 ms (GPU 4.55); DX12 16.75 / 17.25 ms (GPU 5.33): v0.5.0-rc1, 2026-11-12 | recorded |
| `rtx3080ti.first-frame` | `rtx3080ti` | `first-frame` | DX12 warm run | ≤ 3 s | `06` § 4 | `cargo xtask windows-pass` | 5.1 s to the first DX12 frame, warm (miss): rc1. PO-155 v0.9: 2026-12-01, base `4501beb2e0`, MSVC release `vfx_lab`, the `windows-pass` DX12 sequence: fresh pipeline cache, cold 3 s, warm 3 s, measured 60 s of `vfx_lab --deck-check --cap 60`, `REGIA_GPU_INDEX=1`, DXC pair beside the exe; two passes. The first present is now 0.91 s, but it draws no scene (`bound_reason: no_scene`); the first frame that draws the scene (`boot: first_game_frame`) is 21.6 / 18.6 s, the 3 s cold and warm runs never reach it, and the deck-check max frame (the v0.8 reading) is 72.7 ms only because the scene arrives behind boot frames. Vulkan on the same card: first scene frame 1.96 / 2.01 s. Worse than v0.8 on DX12 (presents `bound_reason: no_scene` boot frames while pipelines warm); verdict: owner row (old 5.1 s, new 18.6-21.6 s to the first scene frame) | recorded |
| `rtx3080ti.memory` | `rtx3080ti` | `memory` | `samples/sim_bridge` soak, Windows | ≤ 1.5 GB peak RSS | `06` § 4 | `cargo xtask soak` (Windows build) | - | owed |
| `rtx3080ti.load.sample_level` | `rtx3080ti` | `load` | sample level | ≤ 1.5 s | `06` § 4 | `cargo xtask level-load --runs 7` | - | owed |
| `rtx3080ti.ai-tick` | `rtx3080ti` | `ai-tick` | 900 units, `--clock wall`, host CPU i7-8700K | p99 ≤ 8.3 ms (device line: a consumer desktop, not a build host) | ADR-8561 | `cargo build --release --target x86_64-pc-windows-gnu -p regia_detsim --example scale_soak`, `scale_soak.exe --ai --verify --clock wall --pass-line-ns 8300000` | p50 4.28 / p99 6.27 ms, inside; oracle ok, hash `f57d2a2a3876beb8`; CPU load 25-39 % (live desktop): 2026-11-20 | baseline |
| `rtx3080ti.net-tick.client` | `rtx3080ti` | `net-tick` | 500 interpolated proxies | mean ≤ 0.3 ms | spec 74 § 14 | `cargo build --release --target x86_64-pc-windows-gnu -p regia_net --example net_interp_bench`, run the exe | mean 0.110 / worst 0.262 ms: 2026-11-20 | baseline |
| `rtx3080ti.input-latency` | `rtx3080ti` | `input-latency` | showcase, the rig's display | ≤ 2 display intervals ★ | proposed ★ (ADR-10119) | G-02 | - | tool gap G-02 |

### GTX 1080 (`gtx1080`)

| Row | Device | Metric | Scene / tier | Bar | Source | Command | Baseline | Status |
|---|---|---|---|---|---|---|---|---|
| `gtx1080.frame.sweep_low_1080` | `gtx1080` | `frame` | player sweep replay, `low` profile, 1920x1080 | p99 ≤ 16.7 ms ★ (1080p60 at Low; the card is below the partner game floor) | proposed ★ (ADR-10119); master-plan § 5.1 "needs a budget row" | `cargo xtask nightly-sweep --replay-seconds 60` (binaries built on the build server, ADR-1362 1080p profiles) | p50 / p95 / p99 28.07 / 31.87 / 33.78 ms: integ-v043, 2026-11-09 (miss) | recorded |
| `gtx1080.frame.sweep_high_1440` | `gtx1080` | `frame` | player sweep replay, `high` profile, 2560x1440 | p99 ≤ 33.3 ms ★ (30 fps) | proposed ★ (ADR-10119) | `cargo xtask nightly-sweep --replay-seconds 60` | 86.02 / 93.09 / 95.03 ms (A/B rerun p99 89.95): integ-v043 (miss) | recorded |
| `gtx1080.first-frame` | `gtx1080` | `first-frame` | player sweep cold first launch | ≤ 3 s | `06` § 4 | `cargo xtask nightly-sweep` (cold row) | - | owed |
| `gtx1080.memory` | `gtx1080` | `memory` | `samples/sim_bridge` soak | ≤ 1.5 GB peak RSS | `06` § 4 | `cargo xtask soak` (prebuilt binaries) | - | owed |
| `gtx1080.load.sample_level` | `gtx1080` | `load` | sample level | ≤ 1.5 s | `06` § 4 | `cargo xtask level-load --runs 7` | - | owed |
| `gtx1080.ai-tick` | `gtx1080` | `ai-tick` | 900 units, host CPU | p99 ≤ 8.3 ms (device line: a consumer desktop, not a build host) | ADR-8561 | prebuilt `scale_soak --ai --verify --pass-line-ns 8300000` from `cargo build --release -p regia_detsim --example scale_soak` | - | owed |
| `gtx1080.net-tick.client` | `gtx1080` | `net-tick` | 500 interpolated proxies | mean ≤ 0.3 ms | spec 74 § 14 | prebuilt exe from `cargo build --release -p regia_net --example net_interp_bench` | - | owed |
| `gtx1080.input-latency` | `gtx1080` | `input-latency` | showcase, the rig's display | ≤ 2 display intervals ★ | proposed ★ (ADR-10119) | G-02 | - | tool gap G-02 |

### Intel Arc Pro B65 (`arc`)

| Row | Device | Metric | Scene / tier | Bar | Source | Command | Baseline | Status |
|---|---|---|---|---|---|---|---|---|
| `arc.frame.sweep_high` | `arc` | `frame` | player sweep replay, `high` profile, 1440p | p99 ≤ 16.7 ms ★ (60 fps) | proposed ★ (ADR-10119); master-plan § 5.1 "needs a budget row" | `cargo xtask nightly-sweep --replay-seconds 60` | p50 / p95 / p99 67.24 / 92.91 / 507.58 ms; rerun at load 60 66.74 / 89.68 / 96.36 ms: rc5, 2026-11-14 (miss) | recorded |
| `arc.frame.showcase_ultra` | `arc` | `frame` | showcase table, Ultra, 2560x1440, worst view | p99 ≤ 33.3 ms ★ (30 fps) | proposed ★ (ADR-10119) | `cargo xtask showcase-table --tiers ultra --size 2560x1440` | p50 / p99 49.87 / 81.45 ms: rc5 (miss) | recorded |
| `arc.first-frame` | `arc` | `first-frame` | player sweep cold first launch | ≤ 3 s | `06` § 4 | `cargo xtask nightly-sweep` (cold row) | - | owed |
| `arc.memory` | `arc` | `memory` | `samples/sim_bridge` soak on the Arc | ≤ 1.5 GB peak RSS | `06` § 4 | `cargo xtask soak` | - | owed |
| `arc.load.sample_level` | `arc` | `load` | sample level | ≤ 1.5 s | `06` § 4 | `cargo xtask level-load --runs 7` | - | owed |
| `arc.ai-tick` | `arc` | `ai-tick` | CPU metric | p99 ≤ 4.0 ms (host line), judged on `rtx5090.ai-tick` | ADR-8561 | `rtx5090.ai-tick` | - | n/a: same host CPU as `rtx5090` (the build server); the CPU row is `rtx5090.ai-tick` |
| `arc.net-tick` | `arc` | `net-tick` | CPU metric | p99 ≤ 8.333 / 11.111 / 16.666 ms, judged on `rtx5090.net-tick.server` | spec 120 § 15.2 | `rtx5090.net-tick.server` | - | n/a: same host CPU as `rtx5090` (the build server); the CPU row is `rtx5090.net-tick.server` |
| `arc.input-latency` | `arc` | `input-latency` | showcase, a real display | ≤ 2 display intervals ★ | proposed ★ (ADR-10119) | G-02 | - | tool gap G-02 |

### RX 7900 XTX, the workstation (`rx7900`)

| Row | Device | Metric | Scene / tier | Bar | Source | Command | Baseline | Status |
|---|---|---|---|---|---|---|---|---|
| `rx7900.frame.sweep_high` | `rx7900` | `frame` | player sweep replay, `high` profile, 1440p | p99 ≤ 7.0 ms (a partner game's bar) | spec 27 § 2.5 | `cargo xtask nightly-sweep --replay-seconds 60` (coordinated window, prebuilt binaries) | p50 / p95 / p99 7.84 / 9.70 / 10.27 ms at load 3: rc5, 2026-11-14 (miss). PO-155 v0.9: not re-measured: RX 7900 rows are lead-only on the workstation (coordinated window); verdict: owner row (old 10.27 ms, new: owed to the lead's 7900 window) | recorded |
| `rx7900.frame.showcase_high` | `rx7900` | `frame` | showcase table, High, 2560x1440, worst view | p99 ≤ 7.0 ms | spec 27 § 2.5 | `cargo xtask showcase-table --tiers high --size 2560x1440` | p50 / p99 14.44 / 19.06 ms (worst p99 21.11): rc5 (miss). PO-155 v0.9: not re-measured: RX 7900 rows are lead-only on the workstation (coordinated window); verdict: owner row (old 19.06 ms, new: owed to the lead's 7900 window) | recorded |
| `rx7900.frame.showcase_1080` | `rx7900` | `frame` | showcase table, High, 1920x1080 | p99 ≤ 4.5 ms ★ | spec 27 § 2.5 | `cargo xtask showcase-table --tiers high --size 1920x1080` | - | owed |
| `rx7900.first-frame` | `rx7900` | `first-frame` | player sweep cold first launch | ≤ 3 s | `06` § 4 | `cargo xtask nightly-sweep` (cold row) | - | owed |
| `rx7900.memory` | `rx7900` | `memory` | `samples/sim_bridge` soak | ≤ 1.5 GB peak RSS | `06` § 4 | `cargo xtask soak` (prebuilt, coordinated window) | - | owed |
| `rx7900.load.sample_level` | `rx7900` | `load` | sample level | ≤ 1.5 s | `06` § 4 | `cargo xtask level-load --runs 7` | - | owed |
| `rx7900.ai-tick` | `rx7900` | `ai-tick` | CPU metric | not applied: no CPU row on the maintainers' desktop (see Status) | ADR-8561 | none | - | n/a: the workstation is the maintainers' desktop and the build machines' orchestration host; no CPU rows run there (decision 11-13, no builds on the workstation) |
| `rx7900.net-tick` | `rx7900` | `net-tick` | CPU metric | not applied: no CPU row on the maintainers' desktop (see Status) | spec 120 § 15.2 | none | - | n/a: as `rx7900.ai-tick` |
| `rx7900.input-latency` | `rx7900` | `input-latency` | showcase, the owner's display | ≤ 2 display intervals ★ | proposed ★ (ADR-10119) | G-02 | - | tool gap G-02 |

### Reference classes the build machines does not own

The Bar cell keeps the class's bar, so the row can run the day a device arrives. The purchase is in "Project question".

| Row | Device | Metric | Scene / tier | Bar | Source | Command | Baseline | Status |
|---|---|---|---|---|---|---|---|---|
| `m1.frame` | `m1` | `frame` | `samples/third_person`, High | ≈ desktop reference at High (p99 ≤ 6.9 ms at 1080p) | `06` § 3-4 | buy an M1 8 GB Mac (Project question) | - | not measured: no device |
| `m1.first-frame` | `m1` | `first-frame` | shipping build | ≤ 3 s | `06` § 4 | as `m1.frame` | - | not measured: no device |
| `m1.memory` | `m1` | `memory` | sample | ≤ 1.5 GB RSS (on 8 GB unified memory) | `06` § 4 | as `m1.frame` | - | not measured: no device |
| `m1.load` | `m1` | `load` | sample level | ≤ 1.5 s | `06` § 4 | as `m1.frame` | - | not measured: no device |
| `m1.ai-tick` | `m1` | `ai-tick` | 900 units | p99 ≤ 8.3 ms | ADR-8561 | as `m1.frame` | - | not measured: no device |
| `m1.net-tick` | `m1` | `net-tick` | 500 interpolated proxies | mean ≤ 0.3 ms | spec 74 § 14 | as `m1.frame` | - | not measured: no device |
| `m1.input-latency` | `m1` | `input-latency` | built-in display | ≤ 2 display intervals ★ | proposed ★ (ADR-10119) | as `m1.frame` | - | not measured: no device |
| `desktop-ref.frame` | `desktop-ref` | `frame` | `samples/third_person`, 1080p High | p99 ≤ 6.9 ms | `06` § 4 | buy the class (Project question) | - | no device |
| `desktop-ref.first-frame` | `desktop-ref` | `first-frame` | shipping build | ≤ 3 s | `06` § 4 | as `desktop-ref.frame` | - | no device |
| `desktop-ref.memory` | `desktop-ref` | `memory` | sample | ≤ 1.5 GB RSS | `06` § 4 | as `desktop-ref.frame` | - | no device |
| `desktop-ref.load` | `desktop-ref` | `load` | sample level | ≤ 1.5 s | `06` § 4 | as `desktop-ref.frame` | - | no device |
| `desktop-ref.ai-tick` | `desktop-ref` | `ai-tick` | 900 units | p99 ≤ 4.0 ms (CPU main thread ≤ 3 ms in `06` § 4) | ADR-8561; `06` § 4 | as `desktop-ref.frame` | - | no device |
| `desktop-ref.net-tick` | `desktop-ref` | `net-tick` | dedicated server, 64 clients | p99 ≤ 11.111 ms | spec 120 § 15.2 | as `desktop-ref.frame` | - | no device |
| `desktop-ref.input-latency` | `desktop-ref` | `input-latency` | 60 Hz display | ≤ 2 display intervals ★ | proposed ★ (ADR-10119) | as `desktop-ref.frame` | - | no device |
| `igpu-8gb.frame` | `igpu-8gb` | `frame` | Desktop Low, 1080p × 0.75 | ≥ 60 fps (p99 ≤ 16.7 ms) | `06` § 3 | buy the class (Project question) | - | no device |
| `igpu-8gb.first-frame` | `igpu-8gb` | `first-frame` | shipping build | ≤ 3 s | `06` § 4 | as `igpu-8gb.frame` | - | no device |
| `igpu-8gb.memory` | `igpu-8gb` | `memory` | sample; OS and driver share of 8 GB (KI-PL-001) | ≤ 1.5 GB RSS; shared VRAM measured | `06` § 4; KI-PL-001 (ADR-7977) | as `igpu-8gb.frame` | - | no device |
| `igpu-8gb.load` | `igpu-8gb` | `load` | sample level | ≤ 1.5 s | `06` § 4 | as `igpu-8gb.frame` | - | no device |
| `igpu-8gb.ai-tick` | `igpu-8gb` | `ai-tick` | 900 units | p99 ≤ 8.3 ms | ADR-8561 | as `igpu-8gb.frame` | - | no device |
| `igpu-8gb.net-tick` | `igpu-8gb` | `net-tick` | 500 interpolated proxies | mean ≤ 0.3 ms | spec 74 § 14 | as `igpu-8gb.frame` | - | no device |
| `igpu-8gb.input-latency` | `igpu-8gb` | `input-latency` | 60 Hz display | ≤ 2 display intervals ★ | proposed ★ (ADR-10119) | as `igpu-8gb.frame` | - | no device |
| `partner-floor.frame` | `partner-floor` | `frame` | A partner game chase, High, 1080p | p99 ≤ 15.0 ms (1080p60) | master-plan § 5.1a; spec 26 § 4 | buy the class (Project question) | - | no device |
| `partner-floor.first-frame` | `partner-floor` | `first-frame` | cold pipeline cache | ≤ 8 s ★ to first frame | master-plan § 5.1a | as `partner-floor.frame` | - | no device |
| `partner-floor.memory` | `partner-floor` | `memory` | whole process | VRAM ≤ 6.0 GB ★; RSS ≤ 1.5 GB | master-plan § 5.1a; `06` § 4 | as `partner-floor.frame` | - | no device |
| `partner-floor.load` | `partner-floor` | `load` | 2 km teleport | ≤ 2.0 s ★ | master-plan § 5.1a | as `partner-floor.frame` | - | no device |
| `partner-floor.ai-tick` | `partner-floor` | `ai-tick` | CPU main thread, 200 NPCs | ≤ 4.0 ms ★ | master-plan § 5.1a | as `partner-floor.frame` | - | no device |
| `partner-floor.net-tick` | `partner-floor` | `net-tick` | 500 interpolated proxies | mean ≤ 0.3 ms | spec 74 § 14 | as `partner-floor.frame` | - | no device |
| `partner-floor.input-latency` | `partner-floor` | `input-latency` | 60 Hz display | ≤ 2 display intervals ★ | proposed ★ (ADR-10119) | as `partner-floor.frame` | - | no device |
| `partner-mid.frame` | `partner-mid` | `frame` | A partner game chase, High, 1440p | p99 ≤ 10.5 ms (1440p90) | master-plan § 5.1a; spec 26 § 4 | buy the class (Project question) | - | no device |
| `partner-mid.first-frame` | `partner-mid` | `first-frame` | cold pipeline cache | ≤ 8 s ★ | master-plan § 5.1a | as `partner-mid.frame` | - | no device |
| `partner-mid.memory` | `partner-mid` | `memory` | whole process | VRAM ≤ 9.0 GB ★; RSS ≤ 1.5 GB | master-plan § 5.1a; `06` § 4 | as `partner-mid.frame` | - | no device |
| `partner-mid.load` | `partner-mid` | `load` | 2 km teleport | ≤ 2.0 s ★ | master-plan § 5.1a | as `partner-mid.frame` | - | no device |
| `partner-mid.ai-tick` | `partner-mid` | `ai-tick` | CPU main thread, 200 NPCs | ≤ 4.0 ms ★ | master-plan § 5.1a | as `partner-mid.frame` | - | no device |
| `partner-mid.net-tick` | `partner-mid` | `net-tick` | 500 interpolated proxies | mean ≤ 0.3 ms | spec 74 § 14 | as `partner-mid.frame` | - | no device |
| `partner-mid.input-latency` | `partner-mid` | `input-latency` | 144 Hz display | ≤ 2 display intervals ★ | proposed ★ (ADR-10119) | as `partner-mid.frame` | - | no device |
| `android-ref-adreno.frame` | `android-ref-adreno` | `frame` | arena, Mobile High, frame work | p99 ≤ 16.6 ms | `06` § 4; `budgets/android-reference.ron` | buy the class (Project question), then `cargo xtask android-pass` | - | no device |
| `android-ref-adreno.first-frame` | `android-ref-adreno` | `first-frame` | cold start; first start after install | ≤ 5 s | `06` § 4 | as `android-ref-adreno.frame` | - | no device |
| `android-ref-adreno.memory` | `android-ref-adreno` | `memory` | arena | ≤ 700 MB PSS | `06` § 4 | as `android-ref-adreno.frame` | - | no device |
| `android-ref-adreno.load` | `android-ref-adreno` | `load` | sample level | ≤ 4 s | `06` § 4 | as `android-ref-adreno.frame` | - | no device |
| `android-ref-adreno.ai-tick` | `android-ref-adreno` | `ai-tick` | 900 units | p99 ≤ 8.3 ms | ADR-8561 | as `android-ref-adreno.frame` | - | no device |
| `android-ref-adreno.net-tick` | `android-ref-adreno` | `net-tick` | 500 interpolated proxies | mean ≤ 0.3 ms | spec 74 § 14 | as `android-ref-adreno.frame` | - | no device |
| `android-ref-adreno.input-latency` | `android-ref-adreno` | `input-latency` | panel refresh | ≤ 2 display intervals ★ | proposed ★ (ADR-10119) | as `android-ref-adreno.frame` | - | no device |
| `android-pixel6.frame` | `android-pixel6` | `frame` | arena, Mobile High, frame work | p99 ≤ 16.6 ms | `06` § 4 | buy or return a Pixel 6 class phone (Project question), then `cargo xtask android-pass` | - | no device |
| `android-pixel6.first-frame` | `android-pixel6` | `first-frame` | cold start; first start after install | ≤ 5 s | `06` § 4; P-08 | as `android-pixel6.frame` | - | no device |
| `android-pixel6.memory` | `android-pixel6` | `memory` | arena | ≤ 700 MB PSS | `06` § 4 | as `android-pixel6.frame` | - | no device |
| `android-pixel6.load` | `android-pixel6` | `load` | sample level | ≤ 4 s | `06` § 4 | as `android-pixel6.frame` | - | no device |
| `android-pixel6.ai-tick` | `android-pixel6` | `ai-tick` | 900 units | p99 ≤ 8.3 ms | ADR-8561 | as `android-pixel6.frame` | - | no device |
| `android-pixel6.net-tick` | `android-pixel6` | `net-tick` | 500 interpolated proxies | mean ≤ 0.3 ms | spec 74 § 14 | as `android-pixel6.frame` | - | no device |
| `android-pixel6.input-latency` | `android-pixel6` | `input-latency` | panel refresh | ≤ 2 display intervals ★ | proposed ★ (ADR-10119) | as `android-pixel6.frame` | - | no device |
| `android-low-adreno.frame` | `android-low-adreno` | `frame` | arena, Mobile Low | ≥ 30 fps (p99 ≤ 33.3 ms) | `06` § 3; `budgets/android-low.ron` | buy the class (Project question), then `cargo xtask android-pass --budgets budgets/android-low.ron` | - | no device |
| `android-low-adreno.first-frame` | `android-low-adreno` | `first-frame` | cold start | ≤ 5 s | `06` § 4 | as `android-low-adreno.frame` | - | no device |
| `android-low-adreno.memory` | `android-low-adreno` | `memory` | arena | ≤ 700 MB PSS | `06` § 4 | as `android-low-adreno.frame` | - | no device |
| `android-low-adreno.load` | `android-low-adreno` | `load` | sample level | ≤ 4 s | `06` § 4 | as `android-low-adreno.frame` | - | no device |
| `android-low-adreno.ai-tick` | `android-low-adreno` | `ai-tick` | 900 units | p99 ≤ 8.3 ms | ADR-8561 | as `android-low-adreno.frame` | - | no device |
| `android-low-adreno.net-tick` | `android-low-adreno` | `net-tick` | 500 interpolated proxies | mean ≤ 0.3 ms | spec 74 § 14 | as `android-low-adreno.frame` | - | no device |
| `android-low-adreno.input-latency` | `android-low-adreno` | `input-latency` | panel refresh | ≤ 2 display intervals ★ | proposed ★ (ADR-10119) | as `android-low-adreno.frame` | - | no device |
| `android-low-mali.frame` | `android-low-mali` | `frame` | arena, Mobile Low | ≥ 30 fps (p99 ≤ 33.3 ms) | `06` § 3; `budgets/android-low.ron` | buy the class (Project question), then `cargo xtask android-pass --budgets budgets/android-low.ron` | - | no device |
| `android-low-mali.first-frame` | `android-low-mali` | `first-frame` | cold start | ≤ 5 s | `06` § 4 | as `android-low-mali.frame` | - | no device |
| `android-low-mali.memory` | `android-low-mali` | `memory` | arena | ≤ 700 MB PSS | `06` § 4 | as `android-low-mali.frame` | - | no device |
| `android-low-mali.load` | `android-low-mali` | `load` | sample level | ≤ 4 s | `06` § 4 | as `android-low-mali.frame` | - | no device |
| `android-low-mali.ai-tick` | `android-low-mali` | `ai-tick` | 900 units | p99 ≤ 8.3 ms | ADR-8561 | as `android-low-mali.frame` | - | no device |
| `android-low-mali.net-tick` | `android-low-mali` | `net-tick` | 500 interpolated proxies | mean ≤ 0.3 ms | spec 74 § 14 | as `android-low-mali.frame` | - | no device |
| `android-low-mali.input-latency` | `android-low-mali` | `input-latency` | panel refresh | ≤ 2 display intervals ★ | proposed ★ (ADR-10119) | as `android-low-mali.frame` | - | no device |

## Tool gaps

These are for the v08-budget-matrix-candidate work. A gap row turns `owed` once the tool exists.

| Gap | What is missing | Rows | Proposed tool |
|---|---|---|---|
| G-01 | `cargo xtask level-load` measures the `06` § 4 level load (sample level, ≤ 1.5 s desktop, ≤ 4 s Android) from the load request to the first frame with the start region resident. Host runs are owed until they are recorded. `budgets/android-reference.ron` still has `level_load_ms: None` until a pass reads the stamp. The CPU micro row `level_10k_cooked_load` (spec 14 A2) is a different number | every `*.load.sample_level` row | `cargo xtask level-load --runs 7` (`showcase --level-load-wall-out`) |
| G-02 | Nothing measures input-to-present latency on a device's display. The frame pipelining round (perf-log 2026-11-05) times simulation start to present return on lavapipe under Xvfb. The A13 swapchain wait (perf-log 2026-11-11) is not latency. No spec writes a bar | every `*.input-latency` row | An agent-visible stamp: the sample time of an injected input, and the present-return time of the first frame whose simulation read it, as p50 / p99 in display intervals at the panel's refresh (Fifo). Run on each device's own display, never Xvfb |
| G-03 | The macOS pass has no xtask driver. Its rows are a hand list, and the windowed rows need an unlocked console (rc5 rows not run) | `mac-m5.frame.*`, `mac-m5.first-frame`, `mac-m5.memory` | A `mac-pass` step list (like `windows-pass`) that builds, runs the `regia bench` and windowed showcase rows, and writes one verdict per row |
| G-04 | The Deck pass is shell scripts under `docs/evidence/deck/2026-11-14-v050rc5/`, not an xtask command | `deck.frame.*`, `deck.first-frame`, `deck.memory` | A `deck-pass` command over `cargo xtask dist --target deck` that runs the scripts' rows and writes `budgets.json` like `android-pass` |
| G-05 | The AI soak and the client net micro rows are not in `docs/perf/budgets.ron`, so `cargo xtask perf-budgets` neither reports them nor keeps a per-host baseline | every `*.ai-tick` and `*.net-tick.client` row | Registry entries `ai_soak_tick_p99_900` (capture of the example's JSON p99) and a device column (`.deck`, `.android`, `.n150`) like `query_bench_1000_mixed_calls.*` |
| G-06 | The N150 Very Low row (Auto = Very Low on the forest demo) is a hand-run agent script in the v051 lane's scratch folder, not a `windows-pass` row | `n150.frame.verylow` | A `windows-pass` row: start the demo with no tier argument, `play.hitch_report {seconds 20, warmup_s 5}`, check the 33.3 ms p99 |

## Baseline runs (v0.7 head `4cf3c2caa`)

The `baseline` rows above were run by this change on the v0.7 line head. They run engine-only code; no new code was
needed. The binaries are release builds of `4cf3c2caa` (`git archive` tree, Rust 1.99.0). The results are in
`docs/perf-log.md`, "Round: budget matrix baseline on the v0.7 head (2026-11-20, ADR-10119)".

## Project question

**Hardware decision 3 (S-17, O-11, P-08, W-23, KI-PL-001): which reference hardware does v0.8 measure on?** The build machines
owns none of the `docs/06` § 3 reference classes and none of the partner game tiers. Exit bar 4 needs every row measured, so
each `no device` row needs either a purchase or a ruling that drops it from the matrix.

Default: budgets are measured on the hardware we have. Every `no device` row is dropped from exit bar 4 and listed as
"not part of v0.8" in the release note, with the bar kept here so a later purchase can run it. The Very Low promise
stays on the N150 only (W-23). The macOS rows stay informational on the M5, and the M1 floor is written as
"not measured: no device" (plan § 2.3 item A).

Recommended purchases if the owner prefers to measure the classes (each one closes the listed rows with the existing
commands):

1. A Pixel 6 class or Snapdragon 680 / Adreno 610 phone, about USD 150 used. This closes `android-pixel6.*` or
   `android-low-adreno.*` and P-08's floor-device row. It is the cheapest gap, and Android is the platform most
   likely to break a design (AGENTS.md rule 10).
2. An 8 GB integrated-GPU laptop (Iris Xe or Radeon 680M class). It closes `igpu-8gb.*`, KI-PL-001 and the W-23
   question of a second Very Low device.
3. An RTX 3060 / RX 6600 class card for a farm desktop. It closes `desktop-ref.*`, and with a 3060 Ti it also closes
   `partner-floor.*`, the class a partner game's own gates use.
4. An M1 8 GB Mac (used). It closes `m1.*` and gives the "M1 to M6" Apple budgets of plan item A a floor row.
5. A Snapdragon 8-series phone (Adreno 650 class or later). It closes `android-ref-adreno.*`, the Adreno driver side
   that the Mali-only farm cannot see.

## Forest horizon (informational)

`forest_horizon_overview_high_triangles` (ADR-16494) records color triangles for one High overview pose of the
horizon forest. The budget is Unbudgeted. It is not enforced until a later measurement sets a bar.

`scatter_cpu_frame_p95_us` (ADR-16527) records the p95 microseconds of one small-forest Ultra overview frame
after streaming has settled. The budget is Unbudgeted. It is not enforced. The horizon example's
`FOREST_HORIZON_PHASES=1` rows are the per-path phase times.

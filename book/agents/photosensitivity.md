# Frame-counted flash-start limiter

The opt-in `VfxScene` start gate (ADR-11146) admits at most three effect starts per
rolling window of N frame updates, shared by every system name. Use authored
single-flash effects with this gate. It suppresses the whole start, including the
particle light; it does not alter a frozen `.vfx.ron` definition.

The review's count is from [WCAG 2.2 SC 2.3.1](https://www.w3.org/WAI/WCAG22/Understanding/three-flashes-or-below-threshold.html).
A start count is not a measurement of final image flashes, medical safety advice,
or certification. Flashes inside already-running systems, animation, lightning
outside `VfxScene` (including `Weather::strike`), UI, video and repeated emitter events are outside this gate.
Keep using [`seeing.flash_check`](seeing.md) on the complete captured output.

## Configure and inspect through the agent

Use the existing `vfx.set_param` with neither `instance` nor `system`. The response keeps its existing shape:

```json
vfx.set_param { "param": "flash_window_frames", "value": 60 }
→ { "param": "flash_window_frames", "before": null, "after": 60 }
```

This example uses a host that updates the scene once per displayed frame at fixed
60 Hz. A rolling window contains the current frame and the previous 59 frames.
Multiple requests in one frame each consume a slot. An admitted start at frame 0
expires at frame 60. Quiet frames advance the window. `dt` does not set its length:
calling `update` or `update_budgets` once advances it by one, including with `dt=0`.
Do not use physics substeps as the frame clock. For variable-rate presentation,
choose N for the highest supported display rate, rather than average frame rate;
a smaller value cannot promise three starts per real second.

The setting is runtime-only and off by default. The host API is
`VfxScene::set_flash_window_frames(Option<NonZeroU32>)` and
`VfxScene::flash_window_frames()`. Changing an enabled window blocks new starts
for the new window to retain a conservative budget. Repeating the same value
preserves history, so it can also read the setting via `before` / `after`.
`stop_all` and instance capture/restore do not clear the budget. Passing `null`
disables it; explicitly disabling and re-enabling starts a fresh budget.

`vfx.spawn` returns the existing `refused_by_cap` reason when this gate or a
per-system cap refuses a loaded system. No instance is created or stolen by a
flash-gate refusal. Unknown systems and per-system refusals do not consume slots.
`vfx.set_param` returns `value_out_of_range` for a window other than `null` or an
integer from 1 through 4294967295. The existing `bad_source`, `unknown_param`,
`missing_param` and missing-scene errors retain their meanings on other targets.
The existing RPC envelope and error codes are unchanged.

## Short maintainer look (no flashing display needed)

Run the CPU acceptance fixture and inspect its frame-index transcript:

```sh
cargo test -p regia_agent_render --lib photosensitivity_limiter_caps_flashes -- --nocapture
cargo test -p regia_vfx --lib photosensitivity_limiter_caps_flashes -- --nocapture
```

The agent fixture asks for a start every six frames over 180 frames at a fixed
60 Hz. It must admit frames `0, 6, 12, 60, 66, 72, 120, 126, 132` and refuse the
other 21 requests. Every rolling 60-frame window contains at most three accepted
starts. The VFX fixture also sends a single-pulse envelope through the existing
image analyzer: the uncapped envelope fails, and the capped envelope passes.
The pulse envelope is synthetic; this is not a GPU render or visual sign-off.

For a visual look, use a running VFX host with a loaded single-flash system,
apply the setting above before requesting repeated starts with `vfx.spawn`, and
capture the output with `seeing.flash_check`. Record the host, presentation rate,
system name and report. Do not deliberately display the uncapped fixture. The
owner decides whether this scoped mitigation and its remaining gaps are accepted;
a lane's automated pass does not record that decision.

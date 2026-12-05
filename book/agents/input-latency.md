# Input latency stamp (agents)

`play.input_latency` stamps an injected input (ADR-10506). For each sample it names the earliest
presented frame whose simulation read that sample, and the time from the sample to that frame's
present return. The times are the caller's. A test advances a fake clock and passes the ticks in.
`fifo_interval` is the display interval in those same ticks. The call does not wait, and it does
not read a device display or the wall clock.

A device's own display figure is a later measurement. This page does not set a budget bar.

## Call

| Method | Permission | What it does |
|---|---|---|
| `play.input_latency` | read | Stamp `samples` against `frames` and report nearest-rank p50 and p99 in display intervals. |

```json
play.input_latency {
  "fifo_interval": 8,
  "samples": [
    {"id": 1, "sample_at": 0},
    {"id": 2, "sample_at": 16}
  ],
  "frames": [
    {"frame": 1, "read": [], "present_return_at": 8},
    {"frame": 2, "read": [1], "present_return_at": 16},
    {"frame": 3, "read": [2], "present_return_at": 40}
  ]
}
→ {
  "fifo_interval": 8,
  "count": 2,
  "percentile": "nearest_rank",
  "unit": "display_intervals",
  "samples": [
    {"id": 1, "sample_at": 0, "frame": 2, "present_return_at": 16, "ticks": 16, "intervals_num": 2, "intervals_den": 1},
    {"id": 2, "sample_at": 16, "frame": 3, "present_return_at": 40, "ticks": 24, "intervals_num": 3, "intervals_den": 1}
  ],
  "p50": {"ticks": 16, "num": 2, "den": 1},
  "p99": {"ticks": 24, "num": 3, "den": 1}
}
```

Sample 1 is taken at tick 0. The frame at tick 8 reads nothing. The frame at tick 16 reads sample
1, so the stamp names frame 2 and a latency of 16 ticks, which is `2/1` display intervals when
`fifo_interval` is 8. Sample 2 is taken at tick 16 and read by frame 3 at tick 40: 24 ticks,
`3/1`. Sorted, those latencies are 16 then 24. The nearest-rank p50 is the lower one and the
nearest-rank p99 is the higher one.

## Parameters

| Name | JSON type | Required | Meaning |
|---|---|---|---|
| `fifo_interval` | integer | yes | Display interval in the same ticks as the recorded times. At least 1. A parameter, not a wait. |
| `samples` | array | yes | Injected samples. At most 4096. |
| `frames` | array | yes | Presented frames. At most 4096. |

Each sample object:

| Field | JSON type | Meaning |
|---|---|---|
| `id` | integer | Sample id. A frame's `read` list names this id when the simulation read the sample. `0` is allowed. |
| `sample_at` | integer | Caller-clock tick when the sample was taken. |

Each frame object:

| Field | JSON type | Meaning |
|---|---|---|
| `frame` | integer | Frame index the stamp reports. `0` is allowed. |
| `read` | array of integers | Sample ids the simulation read for this frame. At most 256. An empty array read nothing. A repeated id in one list counts once. |
| `present_return_at` | integer | Caller-clock tick when present returned. |

Frames may be given in any order. The consuming frame is the one with the smallest
`present_return_at` among frames whose `read` contains the id and whose present returned at or
after `sample_at`. Equal present times keep the smaller `frame` index. A later frame that also
lists the id is not the consumer.

## Result

| Field | Meaning |
|---|---|
| `fifo_interval` | The interval the fractions use. |
| `count` | How many samples were stamped. |
| `percentile` | `nearest_rank`. The rank of percentile `p` in `n` samples is `ceil(p/100 * n)`, 1-based. |
| `unit` | `display_intervals`. |
| `samples` | One object per input sample, in the order given: `id`, `sample_at`, `frame`, `present_return_at`, `ticks`, `intervals_num`, `intervals_den`. |
| `p50`, `p99` | `{ticks, num, den}` for that percentile. |

`ticks` is `present_return_at - sample_at`. `intervals_num` / `intervals_den` (and `num` / `den`
on `p50` and `p99`) is that latency divided by `fifo_interval`, reduced by their greatest common
divisor. 16 ticks with `fifo_interval` 8 is `2/1`. 25 ticks with `fifo_interval` 10 is `5/2`. A
present on the sample's own tick is `0/1`.

With 100 latencies the p50 is the 50th and the p99 is the 99th, not the largest.

## Errors

A value of the wrong JSON type, an unknown top-level parameter, a non-object `params`, or an
array of more than 65536 items is `F0002` (see the protocol page). The method's own codes:

| Code | When |
|---|---|
| `input_latency_params` | A required field is missing, a sample or frame is not an object, a nested field is unknown, or a `read` entry is not a non-negative integer. |
| `input_latency_fifo` | `fifo_interval` is 0. |
| `input_latency_empty` | `samples` is empty. |
| `input_latency_too_many` | More than 4096 `samples`, more than 4096 `frames`, or more than 256 ids in one `read` list. |
| `input_latency_duplicate` | A sample `id` or a `frame` index is repeated. |
| `input_latency_clock` | A frame lists a sample and that frame's `present_return_at` is before `sample_at`, even when a later frame also lists the id. |
| `input_latency_unread` | No frame read the sample at or after `sample_at`. |

`input_latency_unread` uses JSON-RPC not-found. The other codes use invalid params.

Size is checked before element shape: 4097 objects are `input_latency_too_many` even when the
objects are incomplete. `fifo_interval` 0 is `input_latency_fifo` even when `samples` is empty.

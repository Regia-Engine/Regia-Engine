# Audio patch v4

Version 4 adds an optional `derivative: Some("parameter")` to a parameter declaration.
All other declarations and layers follow [audio patch v3](audio-patch-v3.md).

```ron
(
    version: 4,
    name: "throttle transient",
    parameters: [
        (name: "throttle", min: 0.0, max: 1.0, smoothing_secs: 0.0),
        (name: "throttle_rate", min: -100.0, max: 100.0,
         derivative: Some("throttle"), smoothing_secs: 0.05),
    ],
    layers: [
        (name: "surge", one_shot: Some((sounds: ["drive/surge.wav"],
         trigger: Rising(parameter: "throttle_rate", threshold: 5.0)))),
    ],
)
```

A derived value starts at zero. Each positive tick takes the change in its source's smoothed
value divided by elapsed seconds. The filter coefficient is `1 − exp(−dt / smoothing_secs)`.
The output clamps to the declared range after filtering. The inspectable target is the
instantaneous rate clamped to that range. Sources may appear later in the declaration or may
themselves be rates. Unknown sources, ambiguous names, cycles, simultaneous reflected bindings,
nonpositive or nonfinite time constants and rate ranges excluding zero are load errors.

Old files migrate through the registered version steps. The v3-to-v4 step stamps the version
and rejects a derivative in a file carrying an older version label. `regia upgrade-project --write`
upgrades old files in place. Ordinary parameters retain their existing slew law.

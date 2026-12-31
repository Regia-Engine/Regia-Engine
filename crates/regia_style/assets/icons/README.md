# Line icons

The line icons of `regia_style::icons` (ADR-16115, ADR-16630, ADR-16640). They are compiled in with `include_str!` behind
the crate's `icons` feature. The editor uses them; the runtime UI depends on `regia_style` without that feature, so
no game build carries them. Every file is an SVG on a 24 × 24 grid with `fill="none"`, `stroke="currentColor"`,
`stroke-width="1.5"` and round caps and joins; the drawing code replaces `currentColor` with a theme color when it
rasterizes the icon.

Sphenisca Regia apps, those ADR-16630 lists, may bundle the same files unmodified on Android and iOS, including store
builds (Play Store, App Store, Steam). Each app records the files with their sha256 in its own licence list and keeps
the licence identifier. Recoloring through theme tokens is allowed; redrawing is not. Third parties and other games
get these icons only through the engine under its licence. The house set stays owner-licensed, and ADR-16630 does not
grant it to third parties.

## `house/`: the house set

The owner's interface icon set, copied unmodified from the brand repository (`piercingxx-branding`,
`ui/icons/svg`, commit 14acecd14ac31077be9b9e78e32b69be4c79ee43; the set is also listed in `ui/dist/icons/icons.json`
there). It is the owner's own work. Do not edit these files here: change the set in the brand repository and copy
it again, then update the hashes below.

| File | sha256 |
|---|---|
| `arrow-down.svg` | 16d7b595184ef2b8c365993d6bb5c16a97a24627667b88db2826fff38f8d64f8 |
| `arrow-left.svg` | 7bfac0b4e2c281f643675f38ced8836edd8f88d05521ac7a039e6d50802f8474 |
| `arrow-right.svg` | 0e62a1627a5b2f9e2c04daa14f3feb020bb178d0f0516edd2dabadd8a7a49743 |
| `arrow-up.svg` | 0605e4e9c0bb267a2ecc4a307b93e6db0970226c6eb51fbfd1d0a1dd66b8528e |
| `attach.svg` | 386046ad7c6ed509fb0dabdbb1f51378ce6e1bd142b3d18a87f6d7ed62dc721b |
| `battery.svg` | 6d5fca1a9ff60379609bed68c55d10a91cac5368b20abf9cce9a2331d0509ca4 |
| `bell.svg` | 0369116340b713ca8f14bb3ea80d8da7396c61888895925c69fd65a8977d3c43 |
| `calendar.svg` | dbf514d218cebad22020306a049afe876e9b6c36c08d8d13ec6a6e270272ad71 |
| `camera.svg` | 8e82c7bf912d393f3762eb4f6a019f8c010812fa0c7f1428c2e0a592edd5e17a |
| `chat.svg` | 07f66362a9ff372bd82647b52476408e8fc81d7ce1008dd1fc5a8bb0e6a67d11 |
| `check.svg` | dc85a8e88b077a476375773dd635850cd4c20fec4b774c30ab12461a3b8d3872 |
| `chevron-down.svg` | 83f9d6f5b82ee4b49edd9974092ad9299dddfebee5dcaca7a18d1ec7e84acb10 |
| `chevron-left.svg` | ef91f3d695f86f160c95e6b382f1c830d2b698855a4faeb8f89051dfe9478971 |
| `chevron-right.svg` | 40a2408c54db3729a232d1de2595201f8bb3619f57cffd7f6a5c05b2cc6a2282 |
| `chevron-up.svg` | b2fd8310856712fe0f0adfd6e2f2d6e6442925b7d99c71d29e45fc07a49826cd |
| `clock.svg` | c8c65db280e080da92f4801d36e0c19f63184952a6b369725bf950cd92effb13 |
| `close.svg` | 55db80d02580014ba76d28da776ff8c09acd670b6ed4e6487eb6534ebc148a87 |
| `code.svg` | 401cef6f50485e2a85055be8d8dcff056923da02041452745f98cd413979541d |
| `copy.svg` | a4a19e422e29540b08551684d00b26f91706f816d58755ca11ee06f639207907 |
| `download.svg` | d5df81983cf7e5f21d7c3ec0556f28ca272ee744514bdf4f729d708345e2e5b3 |
| `drag.svg` | 284f6145c35ab2979f2b265982fc3d84eaee785bead5365ccd0f5a2d2618eee8 |
| `edit.svg` | d0c635688386811ad0752444c17a08149e48da6a8e7f6ed7a9b2652a95914457 |
| `error.svg` | e2298ee181dbf219805a99c78b4d776dc89e968dbb8f6f05df7f44b34d839486 |
| `expand.svg` | da16e124e0cd7da46117cf4b7995bb7221b830d3f1354fc34463e1e719d6103e |
| `external.svg` | 28945bc21d692d488beba0c3859584aa54cfda9a828cba53bfe1a4452a9e009d |
| `eye-off.svg` | 41709152f73a5ddc385a89bf9b0d2cb969a591be9bad37378e8f270c35dda519 |
| `eye.svg` | 02f77fc71c7bc6f4cff323b20d0e0431e813865a97bcc78720fa01434bfbf460 |
| `file.svg` | c13d87755b9ffee301357a279acd4812ccbf6fc9e67868005dcc60faf7967c97 |
| `filter.svg` | f039fae183bd010e423f1a078c806e0f45fea337c10572646b5b470919a3a710 |
| `folder.svg` | 5873c233e8b2bdd7b6ec03608e8ced9fd2391345af62140f1ede826b0ac8fde9 |
| `grid.svg` | fd7af1a00f9be87bf087dde5584d61c2e2da69e740bdcb3ace18ae12c7171aba |
| `home.svg` | c9733a205d26955e080b6f4e52425a9287b56c3e006095a0a9e5e8eca668bebe |
| `image.svg` | cd98ffedca9a5cb59f418ea91bfc21c45c537596ea68f6f4ece7efc440ae32bb |
| `info.svg` | 0195abaacfe1baa14726f9521f8f07a1e16189b5d3dd37a487bf03cc12db5c9c |
| `key.svg` | dab5402ebf4fcff1a98dd3ae2a952be5e548f82a04e80be4cb49d1af9fa7223a |
| `link.svg` | dfbbb7e6e6a11bd1e91911ad8ebd950d371e18eb2a44bf8effcad866136f7074 |
| `list.svg` | 2a5be3b96bc709ff535269095771528cbce3b565e72a0e65a879555cdd719080 |
| `lock.svg` | d66a51ddb5dc40c14e0d6b8b6ec59f6b8d90b1788a3a601907c001db3ee52d4e |
| `logout.svg` | 7fb60f7e87ceb5ad3538d83abd5f499f995fa781a340d8f4f8ad4245154f2090 |
| `mail.svg` | 0ddc9c37ee5ca7a9e418a8a739271b4c76f8b49d7ff82bc95895eade605dcfe7 |
| `map-pin.svg` | 39da6a2a49c8a6d230344e301b0048c782b3fff0921eeb68cc84e5ae0a8d7360 |
| `menu.svg` | ad862abf9fee775160b96b1345b4ddc14f06d7d48efd3834727443c73ce274f6 |
| `mic.svg` | 4b50fef29892e70a89ec04e1faccf4ce3fd248bc5be1e3a54651109d486ab344 |
| `minus.svg` | d9569f3e70b715e0cbfffe382c879335aad118f7c55cb9cfdb54aa0e3950689f |
| `moon.svg` | bb342ce1df868d1b9b46992faf9b3d3e95c6bc025a0d5420ce68eb3767f4b456 |
| `more.svg` | 700532a59556a5e904ac412d41ee4f4453c579347aebb47d87230876f33c8069 |
| `more-vertical.svg` | 7de11978b9e2f0e093c543025a59fbe30690ec404f5f1e8c25caf4d16da9998c |
| `mute.svg` | d1a2750f453c33452665601d88c2320127bbdb461dd3f2f1a885d3cf4a4b6185 |
| `next.svg` | 7746ab55df82e71991e7639f76f1b0577b2e535e6e5183f994f630f440d458dc |
| `ok.svg` | 536965492982dee6e17da9c1b46fd5d4a595951a63e00899a8a86ef1ee1287c2 |
| `pause.svg` | 87e37e41e9e2881583999c68ec216f7ef50b12a01315f267e85b2cae9ace07dc |
| `phone.svg` | 10cd1f72457f0e7d0f9668ac17c4e947353885f75127a31273e9b1f88d5f6865 |
| `pin.svg` | 83fc71ce67f52fbaec82c3f49ce60a1a66867e660744faa0bf26ef96a948f80d |
| `play.svg` | a78b71ef59829753f695aca0a777ec44d9a47f057ef0ebd65ccb717f3c624489 |
| `plus.svg` | be984bc1c2c12af46de7fbfb9cf29515dec564d685605403eebc3eed538e70ac |
| `power.svg` | aa5a5ef9923673dd043923d053136f6a9c516c4722da6bc93610c7c48e6d2e2d |
| `previous.svg` | da2a795ae89b19810503d9a5e4cac275c500c816f29f3825ec6be2789ef81769 |
| `redo.svg` | 33a44085c7968c9d842f0c2bd10434a6d8f7f51aed56039bcd2bcc7699d16b6b |
| `refresh.svg` | 319d5efb5eb90bbf61b042409cb99a456651dd8959103e7a91b110a3c5175eab |
| `search.svg` | badbcc2b6f5481ff097124edf05ea084589290f100331e3be95ebc98abb6ad27 |
| `send.svg` | e161c85f296421089fe8d66d9560a62a67bf93169313fd2feae27c313867f425 |
| `server.svg` | 772cb7339043ba6da342616424e27da048e8f2e2abe35ec6f1a76adb3ad50aac |
| `settings.svg` | 9bd03c500f3a2a6fe8d13fdc8be2ca19ad1b0ad5c370596932ee3ab40eae7a64 |
| `share.svg` | 203d30be6851ad8985baad4196856d3bb8f0d6c5a7d08a463418b49c69cd00e6 |
| `shield.svg` | c20ca301b3e0e2ab96fb0c330d1f41d95a9108a5306c63b7991bede81561fdf5 |
| `sidebar.svg` | 086d6a81320c63fc765541a0bc26f97823d5fb94aa3865fdaa175185d8fddcdb |
| `sort.svg` | 7088a61e8b612821f9dfc3788751beafd786732ff825e3fee4aa3f78717ce834 |
| `stop.svg` | cb423e05d34d23f5c6a2a043fac6fb69208ff2968f4fc21f61b5b2d75ec37df8 |
| `sun.svg` | 7a8c6b1186ef9621b5a9ba9c3fb8f0cfa88533aec3770fcaf9c01e1d4ef9a33c |
| `sync.svg` | 887522e911874ace1b83376bb30ef6628e13e0ca7c0084af084f117e581ec9f1 |
| `terminal.svg` | 73fa0ceee95e036676ec95256b6f24476771cad55e3733daeac99d6a9569ac0a |
| `trash.svg` | 8adba73aa3e2d32e0672a8c921d2b0c13c48e5d6bf01461e7aa8620d68785e83 |
| `undo.svg` | eef8f05fb3b4d1614b2052d0ba5f6de1d49818447ff92050545864043fd22d8e |
| `unlock.svg` | 71dc08f1e6dc8123cc34e0107410d882efd69aaede84a89cbadcc2c20145a40d |
| `upload.svg` | 48e5f18621553718bfc4f2443f04552b800e89132f4ed223fc8ed8cd57c4426e |
| `users.svg` | aa70631226b58f7cef6717a3784bc0c3de4783a5af3f7004af627887d1b08e10 |
| `user.svg` | aa8be87e6b0ed80eea01b90cdc3b6703c5d39b265fbd520c6e5b1c1ceeea79d7 |
| `volume.svg` | 17df5b94dc3ff7110d32b2d14e591bd12e8ef87cd3bf368d3e10cf390d7ce24d |
| `warn.svg` | 5402db15d70dab17dfbbf895c1f2e3f4f7a9243e1a4d31b1c442f34fe3adb0e2 |
| `wifi.svg` | 3b8a28c209914841e4edbdac656bbd08af3ab18fbde473504c73f1b83c58bf79 |

## `editor/`: editor additions

Icons the house set lacks, drawn for the editor in the same style (same grid, stroke, caps and joins; no other
icon set was used as a source). They are candidates for the house set.

| File | Shows | sha256 |
|---|---|---|
| `audio.svg` | a waveform: audio source node | e96ea3dc771cdd7bf24af0ea581e8520cb020ec463327ca96e8be12bd1d6c0d5 |
| `collider.svg` | a dashed box: collider node | a26c0b8412a6121b20acf67c45f0a9d5e22bc7186e029be9f4b729c196cd8892 |
| `global.svg` | a globe: world-space transform | 3611d9bfac3c296718a8a1b42ca1ad78e0e48a68046d8969c0616119b35b52f4 |
| `import.svg` | an arrow into a frame: import | fb5a74e590c30a3a44e99d61d1b559eb7760e9e9777bab9dc831c84a08b39bcd |
| `light.svg` | a bulb: light node | eb9596d7dd39ca7d46117f10d61ae90caadb2b8f2e1166fd171f6119c4663cd2 |
| `local.svg` | an axis tripod: object-space transform | aab591289219615879ebd25ad4678d0746beaee7713509379dd31fc94e952cf9 |
| `mesh.svg` | a cube: mesh node | 81732273af748bec7e6d07ca7901ff9c2d009b2f6a2ccc53e20cc9892479e7e5 |
| `move.svg` | four-way arrows: move tool | 06bccceab2abbc4b72ee7ba2cb8b38618571e2d368852b08e763581abcc13e78 |
| `particle.svg` | scattered dots: particle emitter node | 544ca160e84f49969c97a4953475edc17ba10bb1e23df014b941c67c946c01c1 |
| `physics-body.svg` | a weight: physics body node | 682933f0c1ffaaf8e63320b6029ed0f774ab750450d7ba38f5bd7459e659e39a |
| `prefab.svg` | stacked layers: prefab | c1e538d122d1a98d48ebc397154aabdda067d82db0a8425487b5f73c1bd35fed |
| `project.svg` | a clapperboard: project | 59f3377d356c7b1649f07807057cb2a0949c7de61b0aeaf085f709c15be2e6a2 |
| `rotate.svg` | a circular arrow around a center dot: rotate tool | a7f2f1be8f81dffa67d5d0aa25f27681e3758ae111ef93e39aa81af1cf538650 |
| `scale.svg` | a box with an outward arrow: scale tool | 244a969e53e8a79ac27af48d9cd8641c4b54616af413e8153574a586e7e35aab |
| `scan.svg` | viewfinder corners and a scan line: scan a folder | 546c04ae8baca21e4a59959f0c225412ee2ae39e4949d29b015ae268213f92d0 |
| `scene.svg` | a node tree: scene | de089a1989283fc2e4bba9ea3fc4f9ac6dba1f93536f9727ed5da6873e32ba79 |
| `script.svg` | a page with code brackets: script | 9b867fc63d51178491f51d096cd801c80ab5fd7613c36eebb0a4a2eee6f4fc64 |
| `select.svg` | a pointer arrow: select tool | acfa4156d08eb5bfb56324af22504655d4e11267c0da97a0e9df229bda9be944 |
| `snap.svg` | a magnet: snapping | 03efc363511d3f739a2e4570bb61371c7301148b3ae2160b60fcf90d034592c2 |
| `star-filled.svg` | a filled star: favorite (on) | 935b18088fb859f4f08f0861d232a482e67874a75c2025edc19182414b1f5d99 |
| `star.svg` | an outlined star: favorite (off) | b327ebb861c8c30b83f63808d9b5306fa3618051c19a1155683311dc0ef5f9b8 |
| `step.svg` | a bar and play triangle: step one frame | 0510cbe976c2bd9ad4b3b73013536d06ee29c3a54a982292f59da4669f5df249 |
| `warning-badge.svg` | a circled exclamation mark: row warning badge | 2720ee645dbba63bc068c32a773050f3a7d0c49b4debbc13b47ada2a1b4934ca |

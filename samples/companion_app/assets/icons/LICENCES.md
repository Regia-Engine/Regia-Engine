# Regia Companion Bundled Icons and Licences

Regia Companion (`org.regiaengine.companion`, publisher Sphenisca Regia LLC) bundles unmodified
24 × 24 SVG line icons from the two icon sets authorized under ADR-16630 (amending ADR-16115) and
recorded in ADR-16863. Files are copied unmodified from `crates/regia_style/assets/icons/` (pinned
to main `70dcb8c44e`, `piercingxx-branding` commit `14acecd14ac31077be9b9e78e32b69be4c79ee43` for
`house/`) until the shared `regia_style` crate exists. Recoloring uses theme tokens at draw time;
no icon is redrawn or altered.

## House set (`house/*.svg`) — `LicenseRef-PiercingXX-owner`

Owner-licensed interface icon set (`piercingxx-branding`, `ui/icons/svg`, commit
`14acecd14ac31077be9b9e78e32b69be4c79ee43`). Authorized for Sphenisca Regia LLC apps (including
Google Play and Apple App Store builds) under ADR-16630. Not granted to third parties.

| File | Licence | sha256 |
|---|---|---|
| `house/arrow-left.svg` | `LicenseRef-PiercingXX-owner` | `7bfac0b4e2c281f643675f38ced8836edd8f88d05521ac7a039e6d50802f8474` |
| `house/camera.svg` | `LicenseRef-PiercingXX-owner` | `8e82c7bf912d393f3762eb4f6a019f8c010812fa0c7f1428c2e0a592edd5e17a` |
| `house/check.svg` | `LicenseRef-PiercingXX-owner` | `dc85a8e88b077a476375773dd635850cd4c20fec4b774c30ab12461a3b8d3872` |
| `house/chevron-right.svg` | `LicenseRef-PiercingXX-owner` | `40a2408c54db3729a232d1de2595201f8bb3619f57cffd7f6a5c05b2cc6a2282` |
| `house/close.svg` | `LicenseRef-PiercingXX-owner` | `55db80d02580014ba76d28da776ff8c09acd670b6ed4e6487eb6534ebc148a87` |
| `house/download.svg` | `LicenseRef-PiercingXX-owner` | `d5df81983cf7e5f21d7c3ec0556f28ca272ee744514bdf4f729d708345e2e5b3` |
| `house/error.svg` | `LicenseRef-PiercingXX-owner` | `e2298ee181dbf219805a99c78b4d776dc89e968dbb8f6f05df7f44b34d839486` |
| `house/folder.svg` | `LicenseRef-PiercingXX-owner` | `5873c233e8b2bdd7b6ec03608e8ced9fd2391345af62140f1ede826b0ac8fde9` |
| `house/home.svg` | `LicenseRef-PiercingXX-owner` | `c9733a205d26955e080b6f4e52425a9287b56c3e006095a0a9e5e8eca668bebe` |
| `house/info.svg` | `LicenseRef-PiercingXX-owner` | `0195abaacfe1baa14726f9521f8f07a1e16189b5d3dd37a487bf03cc12db5c9c` |
| `house/key.svg` | `LicenseRef-PiercingXX-owner` | `dab5402ebf4fcff1a98dd3ae2a952be5e548f82a04e80be4cb49d1af9fa7223a` |
| `house/lock.svg` | `LicenseRef-PiercingXX-owner` | `d66a51ddb5dc40c14e0d6b8b6ec59f6b8d90b1788a3a601907c001db3ee52d4e` |
| `house/ok.svg` | `LicenseRef-PiercingXX-owner` | `536965492982dee6e17da9c1b46fd5d4a595951a63e00899a8a86ef1ee1287c2` |
| `house/pause.svg` | `LicenseRef-PiercingXX-owner` | `87e37e41e9e2881583999c68ec216f7ef50b12a01315f267e85b2cae9ace07dc` |
| `house/phone.svg` | `LicenseRef-PiercingXX-owner` | `10cd1f72457f0e7d0f9668ac17c4e947353885f75127a31273e9b1f88d5f6865` |
| `house/refresh.svg` | `LicenseRef-PiercingXX-owner` | `319d5efb5eb90bbf61b042409cb99a456651dd8959103e7a91b110a3c5175eab` |
| `house/send.svg` | `LicenseRef-PiercingXX-owner` | `e161c85f296421089fe8d66d9560a62a67bf93169313fd2feae27c313867f425` |
| `house/settings.svg` | `LicenseRef-PiercingXX-owner` | `9bd03c500f3a2a6fe8d13fdc8be2ca19ad1b0ad5c370596932ee3ab40eae7a64` |
| `house/share.svg` | `LicenseRef-PiercingXX-owner` | `203d30be6851ad8985baad4196856d3bb8f0d6c5a7d08a463418b49c69cd00e6` |
| `house/shield.svg` | `LicenseRef-PiercingXX-owner` | `c20ca301b3e0e2ab96fb0c330d1f41d95a9108a5306c63b7991bede81561fdf5` |
| `house/sync.svg` | `LicenseRef-PiercingXX-owner` | `887522e911874ace1b83376bb30ef6628e13e0ca7c0084af084f117e581ec9f1` |
| `house/trash.svg` | `LicenseRef-PiercingXX-owner` | `8adba73aa3e2d32e0672a8c921d2b0c13c48e5d6bf01461e7aa8620d68785e83` |
| `house/warn.svg` | `LicenseRef-PiercingXX-owner` | `5402db15d70dab17dfbbf895c1f2e3f4f7a9243e1a4d31b1c442f34fe3adb0e2` |
| `house/wifi.svg` | `LicenseRef-PiercingXX-owner` | `3b8a28c209914841e4edbdac656bbd08af3ab18fbde473504c73f1b83c58bf79` |

## Regia Editor line icons (`editor/*.svg`) — `LicenseRef-Regia-Engine`

Line icons drawn for Regia Engine in the house set's style (`crates/regia_style/assets/icons/editor/`).
Authorized for Sphenisca Regia LLC apps (including store builds) under ADR-16630.

| File | Licence | sha256 |
|---|---|---|
| `editor/import.svg` | `LicenseRef-Regia-Engine` | `fb5a74e590c30a3a44e99d61d1b559eb7760e9e9777bab9dc831c84a08b39bcd` |
| `editor/project.svg` | `LicenseRef-Regia-Engine` | `59f3377d356c7b1649f07807057cb2a0949c7de61b0aeaf085f709c15be2e6a2` |
| `editor/scan.svg` | `LicenseRef-Regia-Engine` | `546c04ae8baca21e4a59959f0c225412ee2ae39e4949d29b015ae268213f92d0` |

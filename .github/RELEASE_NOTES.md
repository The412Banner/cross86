A build of cross86, the open-source x86 and x86-64 to ARM64 translator written in Rust by [asLody](https://github.com/asLody), brought up to date with the newest upstream code and keeping this fork's DiRT 4 crash fix. It runs Windows PC games on ARM64 Android devices in the same place FEX is used today.

This update is mostly about stability: programs that change their own code, 32-bit games, and games that close or handle errors in unusual ways.

## New since the last build

All of these come from upstream, by [asLody](https://github.com/asLody) and [yxyyds666](https://github.com/yxyyds666).

**Stability**
- Fixed race conditions when a program changes its own code while it runs.
- Error handling in 64-bit games keeps the state of the older x87 math unit, and drops leftover frames correctly.
- Other threads are paused before a game shuts down, and lock-ups in the 32-bit part are guarded against.
- Unsupported virtual machine instructions are reported to the program the way a real PC does.

**32-bit games**
- AVX registers are saved and restored in full.
- Errors are delivered through the normal Windows route.

**Processor details**
- Games see the real number of processor cores, and the core information they read is more complete.
- A workaround for the random number instruction on Snapdragon Oryon cores.
- A workaround for slow floating-point math on one Oryon core version.
- Faster SHA-1 hashing.

## Fix from this fork

- [`fix(aarch64): resolve branches that test a forwarded constant`](https://github.com/The412Banner/cross86/commit/7c4f8fe6ffcd83c49282661e3b9b9ae2868b0fe3). DiRT 4 stopped at start with a cross86 translator error (`backend_codegen`, `InvalidValueAt`). When code stores a value and then tests it against zero, the optimiser can turn the branch into a test of a constant, which code generation had no place for. Such branches now jump straight to the right target. A regression test is included, and all unit tests pass.

## Game results from the previous build (`0.1.0-7c4f8fe6`), 12 Dec 2026

Red Magic 12 Pro (Adreno 850), Bannerlator main build, Proton 11.0 (14.1) ARM64EC, Banners-AIO Turnip driver.

| Game | Result |
|---|---|
| God of War | Runs |
| DiRT 4 | Runs (it stopped at start before this fix) |
| Cyberpunk 2077 | Runs, built-in benchmark below |

Cyberpunk 2077 v1.63 built-in benchmark, 1280x720, no upscaling, run back to back in the order shown. FEX is FEX-2611+149 nightly.

| Run | Translator | Average fps | Slowest 1 % of frames |
|---|---|---|---|
| 1 | cross86 (first launch) | 18.7 | 5.8 |
| 2 | FEX | 24.3 | 13.0 |
| 3 | FEX | 23.0 | 12.5 |
| 4 | cross86 | 22.8 | 11.9 |
| 5 | cross86 | 23.2 | 14.2 |
| 6 | FEX | 21.0 | 12.0 |
| 7 | FEX | 18.9 | 11.9 |
| 8 | cross86 | 19.1 | 11.5 |

- Once warmed up, cross86 and FEX are within run-to-run variation. Both slow down as the phone heats up.
- The first launch of a game on cross86 is slower and choppier while it translates the game's code for the first time.
- cross86 shows an occasional single hitch of about 0.15 s. FEX's worst frame was about 0.1 s.

## Which file to use

| App | File | Steps |
|---|---|---|
| Bannerlator | `Cross86-{VERSION}.wcp` | Contents → Install Content, pick the file. Then in the container or shortcut settings choose `Cross86-{VERSION}` as FEXCore Version. For 32-bit games also set 32bit Emulator to FEXCore. |
| Winlator forks with a FEXCore list (ARM64EC / bionic builds, for example Winlator Cmod bionic) | `Cross86-{VERSION}.wcp` | Install it in Contents (it shows as FEXCore) and pick it as the FEXCore version. If your app only takes a `.zip`, use `Cross86-{VERSION}.zip`, which holds the same files. |
| Winlator builds with Box64 only (no FEXCore list) | none | These builds have no place for it. |
| DroidDeck | none yet | DroidDeck only accepts its own FEX package types, so it refuses this `.wcp`. A DroidDeck version has not been built yet. |
| Other tools or manual install | `cross86-{VERSION}.tzst` | Upstream's own layout with the original file names. |
| ARM64 Linux (not Android) | `cross86-linux-arm64-{VERSION}.tar.zst` | `loader-linux` runs x86-64 Linux programs. |

- cross86 takes FEX's place for that game. To go back, pick a normal FEXCore version again.
- The app's FEXCore presets and FEX settings do not change cross86. It reads only its own `CROSS86_*` settings.

## Files

- `Cross86-{VERSION}.wcp` / `.zip`: component for Winlator-style apps. It installs in the FEXCore slot, so the two DLLs carry FEX's file names.
- `cross86-{VERSION}.tzst`: upstream layout (`cross86-arm64ec.dll`, `cross86-wow64.dll`, `cross86-cache-service.exe`).
- `cross86-linux-arm64-{VERSION}.tar.zst`: `loader-linux` for ARM64 Linux.
- `SHA256SUMS.txt`, `LICENSE-MIT`, `LICENSE-APACHE`, `LICENSE-SoftFloat-3e.txt`.

## Source

Built from [The412Banner/cross86@{CODE8}]({SERVER}/{REPO}/commit/{CODE}), which is [asLody/cross86@{UPSTREAM8}](https://github.com/asLody/cross86/commit/{UPSTREAM}) plus the fix above, with the release profile, by this fork's `banner-release.yml` workflow (run [{RUN_ID}]({SERVER}/{REPO}/actions/runs/{RUN_ID})).

## Credits and licence

cross86 is by [asLody](https://github.com/asLody) and contributors, dual-licensed MIT or Apache-2.0. Its 80-bit math is based on Berkeley SoftFloat 3e by John R. Hauser. All three licence texts are attached.

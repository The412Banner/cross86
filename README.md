<p align="center">
  <img src="assets/logo.svg" alt="cross86" width="380">
</p>

<p align="center">
  <strong>Fast x86 and x86-64 to ARM64 dynamic binary translation in pure Rust.</strong>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Rust-Pure%20Rust-F97316?style=flat-square&logo=rust&logoColor=white" alt="Pure Rust">
  <img src="https://img.shields.io/badge/Host-ARM64-14B8A6?style=flat-square" alt="ARM64">
  <img src="https://img.shields.io/badge/Runs-Linux%20%C2%B7%20Windows%20x64%20%C2%B7%20Windows%20x86-1F2328?style=flat-square" alt="Platforms">
  <img src="https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-F97316?style=flat-square" alt="License">
</p>

---

**cross86** runs x86 and x86-64 apps and games on ARM64, on both Linux and Windows/Wine.

### Highlights

- **Fast:** Native ARM64 code with a shared code cache.
- **Accurate:** x87, AVX2, x86 memory ordering, self-modifying code.
- **Pure Rust:** Tested against real x86-64 CPUs.

### Supported Targets

| Target | Artifact | What it runs |
| :--- | :--- | :--- |
| **Linux x86-64** | `loader-linux` | x86-64 Linux binaries, toolchains, browsers, and full rootfses |
| **Windows / Wine 64-bit** | `cross86-arm64ec.dll` | 64-bit Windows apps and PC games on ARM64 (with shared code cache) |
| **Windows / Wine 32-bit** | `cross86-wow64.dll` | 32-bit Windows apps and PC games on ARM64 |

### Quick Start

Build and run on ARM64 Linux:

```sh
cargo build --release -p frontend-linux
target/release/loader-linux /path/to/x86_64-binary
```

Build Windows / Wine translator DLLs:

```sh
LLVM_MINGW_ROOT=/path/to/llvm-mingw PROFILE=release bash scripts/package-winemu-tzst.sh
```

### License

Dual-licensed under **MIT** or **Apache-2.0**.

---

## About this fork

This is [The412Banner](https://github.com/The412Banner)'s fork of [asLody/cross86](https://github.com/asLody/cross86). It carries a small number of fixes on top of upstream, listed below. The fork adds ready-made builds on the [Releases](https://github.com/The412Banner/cross86/releases) page, including a `.wcp` component for Winlator-style apps (Bannerlator and others) that installs in the FEXCore slot, and a written study of the code.

### Fixes in this fork

- `fix(aarch64): resolve branches that test a forwarded constant`. DiRT 4 stopped at start with a cross86 translator error (`backend_codegen`, `InvalidValueAt`). When code stores a value and then tests it against zero, the optimiser can turn the branch into a test of a constant, which code generation had no place for. Such branches now jump straight to the right target. A regression test is included.

cross86 is by [asLody](https://github.com/asLody) and contributors. Its 80-bit math is based on Berkeley SoftFloat 3e by John R. Hauser (`LICENSE-SoftFloat-3e.txt`).

### Which file to use

Get the files from the [Releases](https://github.com/The412Banner/cross86/releases) page. `<version>` is the release version, for example `0.1.0-7c4f8fe6`.

| App | File | Steps |
|---|---|---|
| Bannerlator | `Cross86-<version>.wcp` | Contents → Install Content, pick the file. Then in the container or shortcut settings choose `Cross86-<version>` as FEXCore Version. For 32-bit games also set 32bit Emulator to FEXCore. |
| Winlator forks with a FEXCore list (ARM64EC / bionic builds, for example Winlator Cmod bionic) | `Cross86-<version>.wcp` | Install it in Contents (it shows as FEXCore) and pick it as the FEXCore version. If your app only takes a `.zip`, use `Cross86-<version>.zip`, which holds the same files. |
| Winlator builds with Box64 only (no FEXCore list) | none | These builds have no place for it. |
| DroidDeck | none yet | DroidDeck only accepts its own FEX package types, so it refuses this `.wcp`. A DroidDeck version has not been built yet. |
| Other tools or manual install | `cross86-<version>.tzst` | Upstream's own layout with the original file names. |
| ARM64 Linux (not Android) | `cross86-linux-arm64-<version>.tar.zst` | `loader-linux` runs x86-64 Linux programs. |

- cross86 takes FEX's place for that game. To go back, pick a normal FEXCore version again.
- The app's FEXCore presets and FEX settings do not change cross86. It reads only its own `CROSS86_*` settings.
- Each release lists its own test status.

<details>
<summary><strong>Code study: what cross86 is, how it works, strengths, risks, and how it compares with FEXCore and Box64</strong></summary>

This is a summary of a full read of the cross86 source at commit `5d259ea1` (about 290,000 lines of Rust plus about 38,000 lines of assembly and C), done on 12 Dec 2026. FEX and Box64 facts were checked against their code the same day (FEX-2612.1, Box64 v0.4.4 plus its main branch). Findings come from reading the code; device test results are in each release's notes.

**What cross86 is**

cross86 turns PC (x86 and x86-64) program code into ARM64 code while the program runs. It does the same job as FEXCore and Box64. It comes as two Windows-side DLLs that plug into Wine in the same place FEX does (64-bit and 32-bit games), and a Linux runner for x86-64 Linux programs. It was developed privately by one author and published on 11 Dec 2026.

**How it works**

1. It decodes game code with the iced-x86 library and groups it into large regions (up to 640 instructions, 256 under Wine). Small helper functions are pasted into their caller.
2. It translates that into a middle language (an SSA IR, the FEX approach) and cleans it up. The flag clean-up pass is strong. The other passes are local.
3. It generates ARM64 code with game registers pinned to fixed ARM registers. It needs a chip with LSE atomics.
4. Translated pieces jump straight to each other. Returns use the chip's own return predictor through a shadow stack, indirect jumps use small inline caches, and indirect calls patch themselves.
5. When a game faults, exact game state is rebuilt from compact recipes instead of being saved before every risky instruction.

**Strengths**

- Drop-in for FEX in Wine: the 64-bit DLL has the same 20 exports as `libarm64ecfex.dll`, and the 32-bit DLL matches `libwow64fex.dll` minus one optional export. No extra Wine-side library is needed on Android.
- x87 math is exact 80-bit by default and switches to fast 64-bit code automatically when the game itself asks for 53-bit precision.
- Memory ordering (TSO) is chosen per access, with automatic relaxing for stack and thread-private data. It also reads Windows volatile metadata.
- Stop-request checks sit at loop starts.
- A shared code cache between processes and runs (64-bit Windows side, off by default).
- A tester that compares random programs against a real x86 processor.
- No network code, tracking, device-ID reads, licence checks or kill switches were found in what ships. "Telemetry" is a block of local counters, off by default.

**Weak spots and risks**

- No fallback interpreter. An unknown instruction stops translation at that point.
- No AVX-512, 3DNow!, XOP or 16-bit addressing. No SVE or SME use. 256-bit AVX is done as two halves.
- Memory for translated code is never freed while a game runs.
- It guesses some internal Wine syscall numbers from the order of ntdll exports. A patched Wine that changes the order could break it.
- It sets the Turnip option `tu_override_uncached_as_cache_coherent=true` for every game when hardware TSO is not available. Keep this in mind when comparing drivers or translators.
- It reports itself as "cross86 Virtual CPU" with a hypervisor flag, which anti-cheat can see.
- Loops built only from call/return tricks, and very long string copies, do not check for stop requests. It has no special-APC handling of its own.
- It reads no FEX settings. It has its own config files, `CROSS86_*` variables, four presets (default, performance, compat, strict) and per-game profiles by exe name or Steam ID. A bad config file ends the game.
- Its real-processor tester only covers the careful mode, not the faster default, and is not part of CI.
- The 80-bit math comes from Berkeley SoftFloat 3e, but upstream ships no SoftFloat notice. The notice is attached to this fork's releases.
- The Linux runner targets PC-style ARM Linux. As written it should not start on most Android phones (address-space size, 16 KB pages, blocked system calls), and it has no hand-off to native libraries.

**Compared with FEXCore and Box64**

| | cross86 | FEXCore | Box64 / Box64EC |
|---|---|---|---|
| Language, licence | Rust, MIT or Apache-2.0 | C++, MIT | C, MIT |
| Public age | Days, one author | Since 2020 | Since 2020. Box64EC about 3 months, no release yet |
| Design | Middle language plus passes | Middle language plus passes | Direct translation |
| Memory ordering default | Strict, with smart relaxing | Strict | Weak, per-game profiles |
| x87 math | Exact, automatic fast mode | Exact, manual fast switch | Fast only |
| AVX / AVX2 | Yes, two NEON halves | Yes, can use SVE 256 | Yes, two NEON halves |
| AVX-512 | No | No | No |
| Saved code cache | Yes, off by default (64-bit Windows side) | Yes, opt-in | Linux side only |
| Wine 64-bit and 32-bit DLLs | Yes, FEX-compatible | Yes | Yes (64-bit one is new) |
| Native library hand-off | None | Thunks | 282 wrapped libraries |

**What it could be used for**

- An optional translator next to FEX in Winlator-style apps, using the `.wcp` package here.
- Per-game profiles shipped with an app.
- A saved code cache to cut first-run stutter. The cache service file from the `.tzst` must sit next to the DLL for this.
- The licence allows patching and bundling.

</details>

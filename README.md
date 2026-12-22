# Entmoot

Self-hosted voice and chat. A native Rust desktop client (Iced) and a single-binary server, talking QUIC over one UDP port.

**To run a server for your friends**, see [docs/self-hosting.md](docs/self-hosting.md). The Windows app and the Linux server binary are on the [releases page](https://github.com/prokie/entmoot/releases).

## Dependencies

All platforms:

- Rust 1.100.1+ (`rustup`)
- `protoc` (Protocol Buffers compiler)
- A C toolchain and CMake
- Clang / libclang (for `bindgen`)

The server only needs the above. The client and the full workspace also need:

- FFmpeg 6.1+ development libraries (`libavcodec`, `libavutil`, `libswscale`)
- Linux: PipeWire and Opus development libraries, `pkg-config`

### Arch Linux

```sh
sudo pacman -S --needed rustup base-devel cmake clang protobuf pkgconf ffmpeg pipewire opus
```

### Debian / Ubuntu

```sh
sudo apt install build-essential cmake clang libclang-dev protobuf-compiler pkg-config \
  libavcodec-dev libavutil-dev libswscale-dev libpipewire-0.3-dev libopus-dev
```

### Fedora

```sh
sudo dnf install gcc gcc-c++ cmake clang clang-devel protobuf-compiler pkgconf-pkg-config \
  ffmpeg-free-devel pipewire-devel opus-devel
```

### Windows

```powershell
winget install Rustlang.Rustup Kitware.CMake LLVM.LLVM Google.Protobuf Gyan.FFmpeg.Shared
# Point the build at FFmpeg's include/ and lib/ (winget already adds its bin/ to PATH)
$ff = (Get-ChildItem "$env:LOCALAPPDATA\Microsoft\WinGet\Packages\Gyan.FFmpeg.Shared*\ffmpeg*" -Directory)[0].FullName
[Environment]::SetEnvironmentVariable('FFMPEG_DIR', $ff, 'User')
```

- Install the Visual Studio Build Tools with the "Desktop development with C++" workload.
- Use the standalone CMake from winget, not the one bundled with Visual Studio. With Visual Studio 2026 installed, CMake 4.2+ is required (older versions fail with `Could not create named generator Visual Studio 18 2026`). Open a new terminal after installing so it is on `PATH`.
- FFmpeg must be a **shared** 6.1+ build. Restart your terminal after the commands above so `PATH` and `FFMPEG_DIR` take effect.
- If `bindgen` cannot find libclang, set `LIBCLANG_PATH` (e.g. `C:\Program Files\LLVM\bin`).

Opus is built from source on Windows. On Linux you can do the same with `--features entmoot-audio/bundled-opus` instead of installing `libopus`.

## Build

```sh
cargo build --release
```

### Second video library (experimental)

By default, FFmpeg encodes and decodes all video. Two features of `entmoot-app` add [ffmpeg_rs](https://github.com/prokie/ffmpeg_rs), which is then used first, and FFmpeg only for what it can't do. FFmpeg is still needed for building and running.

- `ffmpeg-rs`: hardware encoding and decoding.
- `ffmpeg-rs-software`: also H.264 encoding and H.264/AV1 decoding on the CPU. Building it needs [NASM](https://nasm.us) in `PATH` and a C++ compiler.

```sh
cargo run --release -p entmoot-app --features ffmpeg-rs-software
```

To compare them, set `ENTMOOT_VIDEO_BACKEND` to `ffmpeg` or `ffmpeg-rs`, which uses only that library. Stream Stats shows which one is in use.

## Run

Server (reads `entmoot.toml`, listens on UDP 4433 by default):

```sh
cargo run --release -p entmoot-server -- serve
cargo run --release -p entmoot-server -- invite create   # prints an entmoot:// invite URI
```

Client:

```sh
cargo run --release -p entmoot-app
```

To test with several users on one machine, give each instance its own named profile. Each has its own identity, settings and saved servers, and keeps them across reboots:

```sh
ENTMOOT_PROFILE=alice cargo run -p entmoot-app
ENTMOOT_PROFILE=bob cargo run -p entmoot-app
```

## Release

Bump `version` in the root `Cargo.toml`, commit, then tag and push:

```sh
git tag v0.1.0 && git push origin v0.1.0
```

The `Release` workflow builds `entmoot-<version>-windows-x64.zip` (app, server, FFmpeg and MSVC runtime DLLs) and a static `entmoot-server-<version>-linux-x64.tar.gz`, and attaches them to a draft GitHub release with notes from `git cliff`. Publish the draft by hand. Running the workflow manually builds the files without a release.

The Windows app from this workflow updates itself. It checks the latest published release at startup and every 12 hours (drafts and pre-releases are never offered), and on **Update** it downloads `entmoot-<version>-windows-x64.zip`, checks it against the release's `SHA256SUMS.txt` and replaces its files, which take effect on restart. Keep those file names. Other builds only say that a new release exists.

## Test

```sh
cargo test --workspace
```

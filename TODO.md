# Entmoot TODO

Open roadmap items from [plan.md](plan.md), grouped by phase. Finished work is in the git history.

## Phase 1 — Voice MVP
- [ ] Test X11 global Push-to-Talk on a real X11 desktop (only tested against Xvfb so far).
- [ ] Milestone: hop in voice with friends and A/B test audio quality against Discord.

## Phase 2 — Studio Audio DSP & Diagnostics
- [ ] Test audio device hot-plug recovery on Windows: reopening ended streams, falling back to the system default and back, and following default-device changes.
- [ ] Complete the voice diagnostics overlay: downlink loss % (only the server sees it) and each track's bitrate and codec settings.

## Phase 3 — Text Chat & File Sharing
- [ ] Drag-and-drop on Wayland: winit 0.30 has no Wayland file drops, so dropping only works on X11 (and XWayland), Windows and macOS.
- [ ] Track @mentions on background servers and those received while offline.

## Phase 4 — Screen & Game Streaming + Per-App Audio
- [ ] Test AV1 NVENC (needs RTX 40 / Ada or newer) and AV1 QuickSync (needs Intel Arc or Meteor Lake and newer) on real hardware. The other hardware encoders and decoders are verified.
- [ ] Linux "System Audio" without Entmoot's own playback (e.g. a virtual sink linked to every app stream except Entmoot's). It is disabled on Linux until then, because the sink monitor would echo the voice call to viewers.
- [ ] Stream UI polish: monitor/window picker on Windows (the app always shares the first monitor, without audio), app-audio picker (sources without a window title show as `Process <pid>`), and an include-audio toggle when watching (always on today: muting a stream only silences it locally, so its audio is still downloaded).
- [ ] Sync stream audio to video PTS on the viewer.
- [ ] Publisher congestion control: notice when the uplink can't keep up and lower the bitrate. The 64-frame publish queue rarely fills, because quinn accepts writes into its 32 MiB send window, so the backlog builds inside quinn until the next GOP replaces it.
- [ ] Keep video and file transfers from delaying voice: a separate media connection on the same UDP port, or SFU egress pacing with priority queues. A full uplink's router queue can still delay voice.
- [ ] Downscale large streams cleanly in small tiles (bilinear sampling without mipmaps aliases text when 4K is shown at a fraction of its size).
- [ ] Milestone: 1440p60 / 4K60 at 15–35 Mbps game streaming with crisp text and per-app audio.

## Phase 5 — Webcams, Polish & Release
- [ ] Compile and test the Linux webcam backend (PipeWire Camera portal / V4L2) on Linux.
- [ ] Optional dual-layer simulcast (source + 720p30), with per-viewer layer selection in the SFU.
- [ ] `sfu_loadtest` example in `entmoot-sfu`.
- [ ] Run the release workflow on GitHub (not run yet).
- [ ] Signed updates: sign release packages with a key kept offline and embedded in the app, so a compromised GitHub account or release can't push an update. Today an update is trusted like a manual download (HTTPS and the release's checksums).
- [ ] Packaging: Linux app (AppImage or Flatpak, which must bundle or match FFmpeg 6.1+), Windows installer and code signing (SmartScreen warns today), a published Docker image.
- [ ] Docs: protocol spec and ADRs (`docs/`).
- [ ] Optional Stage 2: Vulkan Video (`gpu-video`) + D3D11/DMA-BUF zero-copy GPU pipeline. Linux VA-API first: PipeWire DMA-BUF with DRM modifiers, imported as VA surfaces and converted to NV12 by VA-API video processing, falling back to CPU buffers if the import fails. Removes the compositor's GPU readback, the capture copy, the CPU conversion and the upload.

## Identity, TLS & Server
- [ ] Store the Ed25519 identity in the OS keyring or an encrypted keyfile (it is a plain 0600 PEM today).
- [ ] Optional 24-word recovery backup for the identity key.
- [ ] Automatic ACME (Let's Encrypt) certificates for domain-hosted servers (loading cert files already works).
- [ ] Full-text message search (SQLite FTS5).
- [ ] Granular Discord-style channel permission bitmasks on top of the Owner/Admin/Member roles. Blob downloads will need the same check: today any member can download a blob whose hash they know.

## Future
- [ ] Music bot
- [ ] Soundboard

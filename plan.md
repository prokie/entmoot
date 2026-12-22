# Entmoot — Architecture & Implementation Plan

> [!IMPORTANT]
> **Architectural Decision: Skip LiveKit, Build a Custom Rust QUIC SFU**
> Because Entmoot targets **native desktop clients (Windows & Linux)** without a browser WebRTC constraint, skipping LiveKit/WebRTC removes massive complexity (SDP, ICE/STUN/TURN, C++ `libwebrtc` builds, sluggish bandwidth ramp-up, and opaque DSP/codec fallbacks). A single-port **QUIC (`quinn`)** transport + custom Rust SFU gives you instant gigabit-friendly bitrates, true 48 kHz stereo Opus, direct hardware AV1/HEVC/H.264 encoding, and a tiny single-binary self-hosted server.

---

## 1. High-Level System Architecture

```mermaid
flowchart LR
    subgraph ClientA["Entmoot Desktop Client (Windows / Linux)"]
        UI["Pure-Rust GUI (Iced + wgpu YUV Shader)"]
        Core["entmoot-client-core (State, Sync, Auth)"]
        Audio["entmoot-audio (WASAPI / PipeWire -> AEC3 -> RNNoise -> Opus)"]
        Video["entmoot-video (WGC / PipeWire DMA-BUF -> HW AV1/HEVC/H.264)"]
        NetA["entmoot-net (Quinn QUIC + BBR)"]
        UI <--> Core
        Core <--> NetA
        Audio <--> NetA
        Video <--> NetA
        Video -->|"NV12 GPU Texture"| UI
    end

    subgraph Server["entmoot-server (Single Rust Binary, 1 UDP Port)"]
        QuicIn["QUIC Listener (UDP 4433, TLS 1.3 + TOFU/ACME)"]
        SFU["entmoot-sfu (Zero-Decode Packet Router & Pacer)"]
        Chat["Chat, Auth & Presence Service"]
        DB["SQLite (WAL Mode)"]
        Blobs["Content-Addressed Blob Store (BLAKE3)"]
        QuicIn <--> SFU
        QuicIn <--> Chat
        Chat <--> DB
        Chat <--> Blobs
    end

    subgraph ClientB["Friend's Client (Windows / Linux)"]
        NetB["entmoot-net (Quinn QUIC)"]
    end

    NetA <==>|"1 UDP Port: Datagrams (Audio) + Streams (Video/Chat/Files)"| QuicIn
    QuicIn <==>|"Zero-Copy Fanout"| NetB
```

### Why This Beats WebRTC/LiveKit for Your Use Case
1. **Single-port self-hosting**: Self-hosters forward **one UDP port** (e.g., `4433/udp`). Clients connect outbound to the server — no ICE candidate gathering, no STUN/TURN server, no Redis, no multi-container LiveKit stack.
2. **Instant high bitrate**: No 10-second WebRTC congestion ramp from 300 kbps up to 15 Mbps. A 1440p60 / 4K60 stream looks razor-sharp from frame 1.
3. **Full hardware video control**: Direct access to NVENC, VA-API, AMF, QuickSync, and Vulkan Video — including **AV1** and **HEVC** (which WebRTC stacks often fail to negotiate or fall back to CPU encoding on Linux).
4. **Unmangled audiophile voice**: Full control over 48 kHz stereo Opus, pure-Rust WebRTC AEC3, and 48 kHz neural noise suppression (RNNoise) with zero hidden WebRTC voice-band filtering.
5. **Zero-decode SFU**: The server never decodes audio or video. It inspects a ~20-byte header and forwards reference-counted `bytes::Bytes` buffers — effortlessly saturating a 1000/1000 link on a mini PC or Raspberry Pi.

---

## 2. Network Protocol & Transport Design

### Connection & TLS Model (Self-Host Friendly)
Every client connects over **QUIC (`quinn`)** with **TLS 1.3** built in. To make open-source self-hosting effortless whether someone has a domain or just a home IP:
- **Standard TLS (Domain + ACME / cert files)**: Normal WebPKI validation when hosted on a domain (e.g. `chat.example.com:4433`).
- **TOFU (Trust On First Use) Cert Pinning**: On first boot, `entmoot-server` generates an Ed25519 self-signed certificate and prints an invite URI containing its SHA-256 fingerprint:
  ```text
  entmoot://home.example.com:4433#fp=<sha256_base64>&invite=<token>
  ```
  Clients pin the server's certificate fingerprint on join — full TLS 1.3 MITM protection with **zero DNS or Let's Encrypt setup required**.

### Traffic Multiplexing Strategy

| Traffic Class | QUIC Primitive | Serialization / Codec | Priority | Loss / Latency Policy |
| :--- | :--- | :--- | :--- | :--- |
| **Voice Audio** | Unreliable Datagrams (RFC 9221) | 18B header + Opus (20ms, optional 10ms) | **Highest** | Never retransmitted by QUIC; Opus in-band FEC + PLC recovers loss with zero head-of-line blocking |
| **Screen/Game Audio** | Unreliable Datagrams (RFC 9221) | 18B header + Stereo Opus (256–320 kbps) | **High** | Same as voice; synchronized to video PTS via shared microsecond media clock |
| **Control, Signaling & Chat** | Reliable Bi-di Stream(s) | Length-prefixed Protobuf (`prost`) | **High** | Ordered, reliable, forward/backward-compatible schema evolution |
| **Screen Share & Webcam Video** | **MoQ-style GOP-per-Uni-Stream** | Length-prefixed encoded frames (AV1/HEVC/H.264) | **Medium** | Zero B-frames; QUIC recovers single lost packets in 1 RTT (~10–25ms on fiber) with zero macroblock artifacts; stale GOPs are `reset()` immediately when a new IDR keyframe arrives |
| **File Uploads / Downloads** | Dedicated Reliable Bi-di Stream | Chunked raw bytes + BLAKE3 digest | **Lowest** | Background stream-priority capped so large uploads never cause voice jitter |

> [!TIP]
> **Why GOP-per-QUIC-Stream Beats Raw UDP for Fiber Video**
> At 20 Mbps / 60 fps, a single IDR keyframe is 150–400 KB (~130–350 UDP packets). Dumping that straight onto raw UDP causes home-router micro-burst drops. Using **1 QUIC unidirectional stream per Group of Pictures (GOP)** gives you `quinn`'s **BBR congestion control + packet pacing** for free, automatically fixes single-packet drops inside a GOP without writing custom RTP NACK/reassembly, and avoids cross-GOP stalls by aborting (`reset()`) any lagging GOP stream when the next keyframe starts.

### Congestion & Pacing Tuning for 1000/1000 Fiber
- Use **`quinn`'s BBR congestion controller** instead of CUBIC (CUBIC collapses harshly on single random packet drops and under-utilizes application-limited live video).
- Increase QUIC `receive_window` / `stream_receive_window` (e.g., 16–32 MB) so gigabit BDP is never throttled by default 1 MB windows.
- **Voice/Video Isolation**: Use two QUIC connections multiplexed on the **same UDP port** (routed by QUIC Connection ID): one for **Control/Chat/Files** and one dedicated to the **SFU Media Engine**. Alternatively, enforce strict SFU egress pacing with priority queues so video keyframes never delay audio datagrams.

### Bandwidth & Egress Capacity Math

| Scenario | Per-Stream Bitrate | Viewers / Listeners | Server Egress | Fits 1000/1000 Home Fiber? |
| :--- | :--- | :--- | :--- | :--- |
| 10 users in voice (3 talking simultaneously) | 192 kbps stereo Opus | 9 listeners each | **~5.2 Mbps** | Easily (0.5%) |
| 5 active webcams (1080p30) | 3 Mbps | 9 viewers each | **~135 Mbps** | Easily (13.5%) |
| 1 game stream (1440p60) | 20 Mbps | 9 viewers | **~180 Mbps** | Easily (18%) |
| 3 concurrent game streams (1440p60) | 20 Mbps | 9 viewers each | **~540 Mbps** | Yes (54%) |
| 3 concurrent 4K60 streams | 35 Mbps | 10 viewers each | **~1,050 Mbps** | Saturates 1 Gbps |

**Design safeguards built in from day 1:**
- **Opt-in stream viewing**: Screen streams are ONLY forwarded to users actively watching that stream (2 viewers watching a 35 Mbps 4K60 stream = only 70 Mbps egress).
- **Configurable server bandwidth cap**: Admins set `max_egress_mbps` in `entmoot.toml`.
- **Optional Dual-Layer Simulcast (Phase 5)**: For open-source users with slower friends, the streamer's HW encoder can optionally publish a second low-cost 720p30 (2.5 Mbps) layer alongside the full-quality source layer, and the SFU picks per-viewer.

---

## 3. Audio Pipeline (`entmoot-audio`)

### Capture & Playback Backends
Bypass `cpal` and implement a thin, clean `AudioBackend` trait directly over OS-native APIs so we get low latency, device hot-plugging, and **per-application audio capture**:
- **Windows**: `wasapi` crate — event-driven shared-mode capture/render (10ms period) + **WASAPI Process Loopback** (`AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS`) to capture a specific game/window's audio tree cleanly without grabbing Discord/voice audio.
- **Linux**: `pipewire` crate — native PipeWire nodes with low latency (5–10ms quantum), clean naming ("Entmoot Voice", "Entmoot Stream Audio"), and direct linking to any running application's PipeWire output node.

### Sender Voice DSP Chain (48 kHz Internal Clock)

```mermaid
flowchart LR
    Mic["Mic Capture (WASAPI / PipeWire)"] --> Resamp["Resample to 48kHz (rubato)"]
    Resamp --> AEC["AEC3 Echo Cancellation (sonora)"]
    Ref["Playback Mix Reference"] -.-> AEC
    AEC --> NS["Neural Denoise 48kHz (RNNoise / toggleable)"]
    NS --> Gate["VAD + Noise Gate + Hold/Release OR Push-to-Talk"]
    Gate --> AGC["Optional AGC2 + Soft Limiter (-1 dBFS)"]
    AGC --> Opus["Opus Encoder (128-256kbps, In-Band FEC, DTX)"]
    Opus --> Net["QUIC Unreliable Datagram"]
```

- **Echo Cancellation**: `sonora` (pure-Rust port of WebRTC AEC3 + AGC2 — zero C++ build headaches; toggleable off for closed-back headset users).
- **Neural Noise Suppression**: `nnnoiseless` (RNNoise at full-band 48 kHz, low CPU), with WebRTC's classic suppressor and an "Off / Studio Mic" bypass. DeepFilterNet3 (`deep-filter-rt`) was tried and removed: in use it sounded worse than these.
- **Push-to-Talk (PTT) on Wayland & Windows**:
  - Windows: Win32 raw input / `RegisterHotKey`.
  - Linux Wayland: **XDG Desktop Portal `GlobalShortcuts`** (`ashpd::desktop::global_shortcuts`) — works cleanly across KDE, GNOME, and Hyprland without needing X11 hacks (with X11 fallback when not on Wayland).
- **Separate Screen/Game Audio Track**: Captured via WASAPI Process Loopback / PipeWire app node -> encoded with **48 kHz Stereo Opus @ 256–320 kbps (`OPUS_APPLICATION_AUDIO`)** so game soundtracks and spatial audio are completely untouched by voice DSP.

### Receiver Mixer & Real-Time Thread Hygiene
- **Per-track adaptive jitter buffer**: Targets 20–40ms on fiber, gracefully expands under jitter spikes, and invokes Opus FEC/PLC on drops.
- **Per-user controls**: Individual volume slider (`0%–200%` with soft-clipping limiter), local mute, and optional **stream ducking** (attenuate game stream audio slightly while friends speak).
- **Lock-free audio callback**: OS audio threads communicate via lock-free SPSC ring buffers (`rtrb` / `ringbuf`) with **zero heap allocations and zero mutexes** on the real-time thread.

---

## 4. Video Pipeline (`entmoot-video`)

### Capture Sources
- **Windows Screen / Window**: **Windows Graphics Capture (WGC)** (`windows-capture` / `windows` crate) — D3D11 GPU surfaces, smooth capture of DX11/DX12/Vulkan games, automatic HWND → PID lookup to auto-select the matching WASAPI per-app audio loopback!
- **Linux Screen / Window**: **XDG Desktop Portal ScreenCast (`ashpd`) + PipeWire (`pipewire`)** — native Wayland & X11 support delivering **DMA-BUF** GPU frames directly from the compositor. Because Wayland's screencast portal doesn't auto-bind an app's audio, the stream picker pairs it with a live PipeWire audio-stream dropdown (e.g., *Game*, *Browser*, *System Audio*).
- **Webcams**: Media Foundation on Windows, PipeWire Camera Portal / V4L2 on Linux (`nokhwa` or thin native wrappers).

### Codec Strategy & Encoding Settings
Negotiate per-stream codec based on sender HW encoder + viewer decode capabilities:
1. **AV1** (best sharpness-per-bit for text/HUDs; RTX 40/50, RX 7000/9000, Intel Arc).
2. **HEVC / H.265** (excellent quality, broad HW support across older GPUs, 10-bit ready).
3. **H.264** (universal fallback).

**Quality tuning for 1000/1000 fiber:**
- Presets: `1080p60 @ 12 Mbps`, `1440p60 @ 22 Mbps`, `4K60 @ 35 Mbps`, `1440p120 @ 35 Mbps`, plus custom bitrate slider.
- Low-latency encoder flags: **0 B-frames**, `zerolatency` tuning, 2-second GOP + instant on-demand IDR keyframe when a new viewer joins (PLI message).
- Optional **"Sharp Text (4:4:4)"** toggle for HEVC/AV1/H.264 when hardware supports it (eliminates blurry red/blue text during code pairing!).

### Hardware Encode/Decode Abstraction (Staged to Avoid Driver Rabbit Holes)
Isolate encoding/decoding behind an internal trait (`VideoEncoder` / `VideoDecoder`) accepting `VideoFrame` (supporting both CPU NV12/I420 and GPU handles):
- **Stage 1 (Locked for v1)**: Use **`rsmpeg` (FFmpeg `libavcodec`)** with runtime hardware probing (`av1_nvenc`/`hevc_nvenc`/`h264_nvenc`, `*_vaapi`, `*_amf`, `*_qsv`, plus `dav1d`/`libx264` software fallback). The Cargo feature `ffmpeg-rs` adds our own `ffmpeg_rs` as a second backend, which is tried first.
- **Stage 2 (Zero-Copy GPU Perfection)**: Add direct **Vulkan Video (`gpu-video`)** + **D3D11/DMA-BUF zero-copy** backends so frames stay 100% in VRAM from capture → encode → network → decode → `wgpu` shader display.

### Zero-Decode Server Passthrough (No Server Transcoding)
- **The server NEVER transcodes or decodes livestreams.** `entmoot-sfu` is a pure zero-decode passthrough forwarder: it parses a tiny frame/packet header (`track_id`, `gop_id`, `is_keyframe`, `pts_us`) and fans out the exact encoded AV1/HEVC/H.264 bitstream (`bytes::Bytes`) to subscribed viewers.
- **Codec mismatch handling without transcoding**: Clients advertise supported hardware decoders on connect; auto-mode selects the best codec all viewers can decode cleanly (AV1 → HEVC → H.264), with fast `dav1d` software AV1 decode as fallback.
- **Mixed-bandwidth handling without transcoding**: On 1000/1000 fiber, streamers publish a single full-quality layer passed straight through. If future open-source users need lower-bitrate viewers, the *sender's* GPU can optionally publish a second lightweight simulcast layer (e.g., 720p30) and the SFU simply routes whichever layer each viewer selects.

---

## 5. Pure-Rust Desktop UI (`entmoot-app`)

### Framework Recommendation: **Iced** (Runner-up: **GPUI**)

| Criteria | **Iced** (Recommended) | **GPUI** (Runner-up) | **egui** |
| :--- | :--- | :--- | :--- |
| **GPU Video Rendering** | **Direct `wgpu` shader widget** (GPU NV12→RGB shader, zero CPU color conversion) | Possible via custom elements, less documented across Win/Linux | Trivial `wgpu` texture register |
| **Windows & Linux Stability** | Mature Wayland, X11, Win32 (powers COSMIC DE) | Rapidly evolving alongside Zed | Very stable |
| **Discord-like Chat UX** | Native markdown widget, clean layouts, retained styling | Best-in-class text & 120fps scrolling | Immediate mode re-renders full UI at 60fps during video; less polished look |
| **Architecture Fit** | Clean Elm state + bypass Elm messages for video via `Arc<AtomicFrameSlot>` | Reactive entity/view model | Immediate mode |

> [!NOTE]
> **Critical Decoupling Rule**: All networking, auth, message cache, audio DSP, and video decode live in headless crates (`entmoot-client-core`, `entmoot-audio`, `entmoot-video`). `entmoot-app` is purely a thin view layer — if you ever want to swap Iced ↔ GPUI or build a TUI/mobile client later, zero core logic changes.

### Video Rendering Pattern in Iced
To avoid pushing 60fps raw buffers through Elm messages:
1. The video decoder thread writes decoded **NV12** planes (Y + UV) into a double-buffered `Arc<VideoSurface>` (or `wgpu::Texture` handle).
2. A lightweight `VideoFrameReady(TrackId)` tick triggers a redraw of the `wgpu` Shader widget.
3. A tiny WGSL fragment shader converts **NV12 (BT.709) → sRGB** directly on the GPU — negligible CPU usage even with 4 simultaneous 1440p60 streams open.

---

## 6. Server, Persistence & Self-Hosting (`entmoot-server`)

Designed from day 1 for **zero-friction open-source self-hosting**:
- **Single Static Binary** + single config file (`entmoot.toml`) + optional `Dockerfile` and `systemd` unit.
- **Database**: Embedded **SQLite** (WAL mode, `sqlx` with compile-time checked queries + migrations, FTS5 message search). Zero external DB required!
- **Blob Store**: Content-addressed local storage (`./data/blobs/<xx>/<blake3>`) with configurable max file size, total disk quota, and automatic WebP thumbnail generation for fast chat image previews.

### Identity & Permissions (Decentralized, No Central Auth Server)
- **Ed25519 Keypair Identity**: On first launch, the client generates an Ed25519 keypair (stored in OS keyring / local encrypted keyfile + optional 24-word recovery backup).
- **Invite-Based Onboarding**:
  1. Server owner creates an invite (CLI or in-app): single-use, time-limited, or unlimited.
  2. Friend pastes `entmoot://host:4433#fp=...&invite=...` into client.
  3. Client verifies TOFU cert fingerprint, signs an auth challenge with its Ed25519 key, claims the invite, and sets display name + avatar.
  4. Same client seamlessly saves and switches between **multiple self-hosted Entmoot servers**.
- **v1 Roles**: `Owner`, `Admin`, `Member` (modeled cleanly in SQLite so granular Discord-style channel permission bitmasks drop in later without breaking migrations).

### Core SQLite Schema (v1)
- `users (id, public_key_ed25519 UNIQUE, display_name, avatar_blob_id, role, created_at)`
- `invites (code PRIMARY KEY, created_by, max_uses, uses, expires_at)`
- `channels (id, name, kind ['text'|'voice'], position, bitrate_cap_kbps, created_at)`
- `messages (id [ULID], channel_id, author_id, content, reply_to_id, created_at, edited_at, deleted_at)`
- `attachments (id, message_id, blob_hash, filename, mime_type, size_bytes, width, height, thumb_hash)`
- `reactions (message_id, user_id, emoji, PRIMARY KEY(message_id, user_id, emoji))`
- `read_states (user_id, channel_id, last_read_message_id)`

---

## 7. Cargo Workspace Layout

```text
entmoot/
├── Cargo.toml                   # Workspace root (edition 2024)
├── crates/
│   ├── entmoot-proto/           # Protobuf (.proto + prost) messages, media packet headers, shared IDs
│   ├── entmoot-net/             # Quinn QUIC setup, BBR config, TOFU cert pinning, framing helpers
│   ├── entmoot-sfu/             # Room state, track registry, zero-copy audio/video fanout, PLI, pacing
│   ├── entmoot-server/          # Single binary: SQLite, Ed25519 auth, invites, chat, blobs + SFU
│   ├── entmoot-audio/           # WASAPI + PipeWire I/O, sonora AEC3/AGC2, RNNoise, Opus, mixer
│   ├── entmoot-video/           # WGC + PipeWire/ashpd capture, HW encode/decode, webcam capture
│   ├── entmoot-client-core/     # Headless client engine: multi-server manager, sync, audio/video glue
│   └── entmoot-app/             # Pure-Rust GUI binary (Iced + wgpu NV12 shader, tray, PTT hotkeys)
├── deploy/                      # Dockerfile, docker-compose.yml, entmoot-server.service
└── docs/                        # Self-hosting guide, protocol spec, ADRs
```

> [!TIP]
> **Standalone Test Harnesses**: `entmoot-audio`, `entmoot-video`, and `entmoot-sfu` should each include CLI examples (`voice_loopback`, `screen_encode_bench`, `sfu_loadtest`) so you can verify audio DSP, 4K60 HW encoding latency, and gigabit SFU throughput independently before wiring them into the GUI.

---

## 8. Phased Implementation Roadmap

### Phase 0 — Foundation & Wire Protocol
- Convert root [Cargo.toml](file:///home/pontus/Repositories/Github/prokie/entmoot/Cargo.toml) into a Cargo workspace.
- Implement `entmoot-proto` (Protobuf control schema + binary media headers) and `entmoot-net` (`quinn` + BBR + TOFU certificate verification).
- Stand up `entmoot-server` with SQLite migrations, `entmoot.toml` bootstrap, and Ed25519 invite auth.
- **Verification**: Integration test authenticating two headless clients over QUIC with TOFU pinning.

### Phase 1 — Usable Audiophile Voice MVP
- Implement `entmoot-sfu` voice room routing (zero-copy `Bytes` datagram fanout, active speaker events).
- Implement `entmoot-audio`: WASAPI (Windows) + PipeWire (Linux), 48 kHz stereo/mono Opus, adaptive jitter buffer, per-user volume mixer, VAD + PTT (`ashpd` GlobalShortcuts on Wayland + Win32 on Windows).
- Build minimal `entmoot-app` (Iced): join via invite URI, server/channel sidebar, voice roster with speaking rings, mute/deafen, per-user volume sliders.
- **Milestone**: You and your friends can hop in voice and A/B test audio quality directly against Discord.

### Phase 2 — Studio Audio DSP & Diagnostics
- Add `sonora` (pure-Rust WebRTC AEC3 + AGC2) and `nnnoiseless` (48 kHz RNNoise neural noise suppression) + live mic loopback test in Settings.
- Add device selection, hot-plug recovery, and live voice diagnostics overlay (RTT, jitter, loss %, bitrate, active codec).

### Phase 3 — Persistent Text Chat & File Sharing
- Implement text channels in `entmoot-server` & `entmoot-client-core`: cursor pagination (ULID), real-time fanout, replies, reactions, edit/delete, unread markers.
- Implement chunked file uploads/downloads over QUIC streams with BLAKE3 deduplication and server-side WebP thumbnailing.
- Build Iced chat UI: Markdown rendering (headings, links, syntax-highlighted code blocks), inline image viewer, drag-and-drop & clipboard image paste.

### Phase 4 — High-Bitrate Screen & Game Streaming + Per-App Audio
- Extend `entmoot-sfu` with video tracks (GOP-per-QUIC-stream, opt-in Watch Stream subscription, PLI keyframe forwarding, stale GOP cancellation).
- Build capture backends: Windows WGC + WASAPI Process Loopback; Linux `ashpd` ScreenCast + PipeWire DMA-BUF + PipeWire app-audio picker.
- Build hardware AV1/HEVC/H.264 encode/decode pipeline + stereo 256 kbps game-audio track + custom `wgpu` NV12→sRGB video shader widget in Iced.
- **Milestone**: 1440p60 / 4K60 @ 15–35 Mbps game streaming with crisp text and per-app audio.

### Phase 5 — Webcams, Polish & Open-Source Release
- Add webcam capture & multi-tile video grid layout (spotlight + filmstrip + fullscreen popout).
- Add optional dual-layer simulcast (source + 720p30) and server egress caps for general self-hosters.
- Package releases (Linux binary/AppImage, Windows installer, `entmoot-server` Docker image + systemd unit) and write self-hosting docs.
- *(Optional Stage 2 optimization)*: Direct Vulkan Video (`gpu-video`) + D3D11/DMA-BUF zero-copy GPU pipeline.

---

## 9. Locked-In Architectural Decisions

- **GUI Framework**: **Iced** (pure Rust, native `wgpu` NV12→sRGB video shader widgets, Wayland/X11/Windows stability), strictly decoupled from `entmoot-client-core`.
- **Video Codec Layer (v1)**: **`rsmpeg` (FFmpeg `libavcodec`)** behind our internal `VideoEncoder`/`VideoDecoder` trait for cross-vendor hardware acceleration (NVENC, VA-API, AMF, QuickSync), with Stage-2 Vulkan Video zero-copy upgrade path.
- **Media Server Policy**: **100% zero-decode passthrough SFU** — no server-side video or audio transcoding.
- **Identity & TLS Model**: **Passwordless Ed25519 client keypairs + invite URIs** with **TOFU SHA-256 certificate pinning** (`entmoot://host:4433#fp=...&invite=...`).

# Entmoot TODO

Roadmap items from [plan.md](plan.md), grouped by phase. Checked items are done.

## Phase 1 — Voice MVP
- [x] SFU active-speaker events: senders flag speech frames (`FLAG_SPEECH`), and the SFU sends the room's speaker set when it changes, so speaking rings also work while deafened.
- [x] X11 global Push-to-Talk on X11 sessions (polls key and mouse-button state, falling back to the `GlobalShortcuts` portal). Tested against Xvfb, not yet on a real X11 desktop.
- [x] Show who is in each voice channel (and their mute/deafen state) to everyone connected, not just people in that channel.
- [ ] Milestone: hop in voice with friends and A/B test audio quality against Discord.

## Phase 2 — Studio Audio DSP & Diagnostics
- [x] 48 kHz RNNoise neural noise suppression (`nnnoiseless`), next to WebRTC's classic suppressor. DeepFilterNet3 (`deep-filter-rt`) was removed: it sounded worse than RNNoise, Classic or none, and pulled in `tract`. Configs that chose it load as RNNoise.
- [x] Noise suppression, AEC3 and AGC2 off by default; users opt in from voice settings. Saved configs keep their choices.
- [x] Audio device hot-plug recovery: the voice engine reopens a microphone or speaker stream that ended (unplugged, audio server restarted), uses the system default while the chosen device is missing and goes back to it, and follows default-device changes on Windows. PipeWire already moves streams between devices on its own. Windows parts not yet tested on Windows.
- [ ] Complete the voice diagnostics overlay: downlink loss % (only the server sees it) and each track's bitrate and codec settings. Packet counts, xruns, AEC ERLE, per-track jitter, RTT, uplink loss and connection throughput are shown.

## Phase 3 — Text Chat & File Sharing
- [x] Live presence: the server pushes online/offline changes, new members and renames to every connected client.
- [x] Channel creation and management dialogs in `entmoot-app`: Admins and Owners create, rename, reorder and delete channels (`UpdateChannel` / `DeleteChannel`), and the server pushes the channel list to every client after each change. Deleting a voice channel removes everyone in it.
- [x] Voice channel bitrate caps: clients send voice at their preferred bitrate lowered to the channel's `bitrate_cap_kbps`, and follow cap changes live. The voice bar and audio settings show when the cap applies. Clients apply the cap themselves; the SFU does not check it.
- [x] Syntax highlighting in Markdown code blocks (`iced` `"highlighter"` feature, with bat's extended syntax set). Messages with code blocks are parsed off the UI thread, since highlighting one can take tens of milliseconds.
- [x] Chunked file uploads and downloads (`BlobTransport` in `entmoot-client-core`), each on its own QUIC bi-di stream at the lowest send priority: quinn packs voice datagrams first, then streams by priority, so file bytes never go ahead of voice, control or video on the connection. A full uplink's router queue can still delay voice; that is shared with the video item in Phase 4.
- [x] `blake3` content-addressed blob store (`./data/blobs/<xx>/<blake3>`) with deduplication (re-uploads send nothing), a per-file size limit and a total disk quota (`max_file_size_mb`, `blob_quota_gb`). Any member can download a blob whose hash they know, which is fine until per-channel permissions exist.
- [x] Server-side WebP thumbnails for uploaded images, and attachment linking on `SendMessage` (`attachments` table). When a PNG, JPEG, GIF or WebP upload is stored, the server records its displayed size (EXIF orientation applied) and a lossy WebP thumbnail fitting 512×512 (`blob_images` table). Messages attach up to 10 uploaded files and may then have no text. Only files the server could decode get an `image/*` MIME type.
- [x] Delete blobs that no message or avatar references: hourly, the server deletes files of deleted messages and channels (with their thumbnails), and uploads not attached within 24 hours. A blob's modification time marks its last upload, so re-uploading an old one restarts the 24 hours.
- [x] Attachments in `entmoot-app`: a file picker (`rfd`, the XDG portal on Linux), drag-and-drop and Ctrl+V of clipboard images (`arboard`) upload into the composer at once, with progress; the message is sent when they finish. Images show as thumbnails and open full size in a viewer; other files show as cards with Save. The core downloads and decodes images off the UI thread into a per-server cache (`~/.cache/entmoot/images`, trimmed to 1 GiB at startup), and the app keeps only the open channel's thumbnails decoded.
- [ ] Drag-and-drop on Wayland: winit 0.30 has no Wayland file drops, so dropping only works on X11 (and XWayland), Windows and macOS.
- [x] Animated GIF and WebP attachments play in the image viewer, looping with each frame's delay (delays of 10 ms or less show for 100 ms, like browsers). Decoded frames are capped at 256 MiB per image, and a truncated file plays up to the bad frame. GIFs shown still get a badge.
- [x] Play animated images inline in chat. Animated GIFs and WebPs get an animated lossy WebP thumbnail fitting the 400×300 inline box, at most 32 MiB decoded (longer animations keep every second or fourth frame, each shown for the frames it replaces) and 512 Mpx decoded on the server. Inline animations share 256 MiB in the client, newest messages first; older ones show their first frame. Animations pause while no Entmoot window has focus. GIFs uploaded before this keep their still thumbnails.
- [x] Pasting files copied in a file manager: Ctrl+V attaches the clipboard's files (`arboard` file lists: `CF_HDROP` on Windows, `text/uri-list` on X11 and Wayland, file URLs on macOS) like dropped ones, ahead of its image, since file managers may add an icon. The paths or names file managers also put on the clipboard as text are taken out of the composer again. Folders fail with "folders can't be attached".
- [x] User avatars: picked in Settings or the join view, kept with the profile as the image's middle square (a PNG of at most 512×512), and set on every server when connecting (`SetAvatar`), uploading it only if the server lacks it. The server stores a lossy WebP of at most 256×256 as the avatar blob (`users.avatar_blob_hash`), remembers the image it came from so setting it again needs no upload, and pushes the change to every client. Shown in chat, the member list, voice channel lists and the voice stage, with the member's initial on a colour of their own until it loads. Animated images use their first frame.
- [x] @mentions: messages carry `<@USER_ID>` tokens (`entmoot_proto::mention`; plain text inside code), shown as `@Name` pills that follow renames. Typing `@` in the composer suggests members (↑/↓, Tab or Enter, Esc), and `@Name`s are sent as tokens, also when members share a name. Messages mentioning you are highlighted, channels show a red `@N` badge, a Mention sound plays, and the taskbar flashes while Entmoot is unfocused. Mentions on background servers and those received while offline aren't tracked.
- [x] Voice moderation and AFK: right-clicking someone in voice (sidebar or stage) opens a menu with View Profile, Mute for Me with their volume, and Kick from Voice. The profile card shows avatar, role, presence, voice channel and short key. Admins kick Members and Admins, Owners anyone, nobody themselves (`KickFromVoice`; the kicked client gets `VoiceKicked` and may rejoin). A voice channel can be made the server's only AFK channel with a 1 min–24 h timeout (`afk_timeout_secs`); clients move themselves there after not speaking that long, so a client that ignores it stays put.

## Phase 4 — Screen & Game Streaming + Per-App Audio
- [x] `entmoot-video` crate with `VideoEncoder` / `VideoDecoder` traits over CPU `VideoFrame`s (GPU handles are part of Phase 5's Stage 2).
- [x] SFU video tracks: GOP-per-QUIC-uni-stream forwarding, opt-in "Watch Stream" subscriptions, rate-limited PLI keyframe forwarding (`RequestKeyframe`, plus automatic PLI when a viewer falls behind), and `reset()` of stale GOP streams when a new keyframe starts.
- [x] Hardware AV1/HEVC/H.264 encode and decode via FFmpeg (`bindgen`) with NVENC, VA-API, AMF and QuickSync, falling back to `libsvtav1`/`libx265`/`libx264` and `libdav1d`.
- [x] Encoder settings: quality presets (1080p60 @ 12 Mbps up to 4K60 / 1440p120 @ 35 Mbps), runtime bitrate changes, 0 B-frames, `zerolatency`, 2 s GOP, on-demand IDR for new viewers, optional 4:4:4 "Sharp Text" mode.
- [x] `screen_encode_bench` example in `entmoot-video`.
- [x] Client video pipeline in `entmoot-client-core`: `ClientCommand`s to start/stop/watch streams, stream and keyframe-request events, and publisher (capture → encode → GOP streams) and viewer (GOP streams → decode → `VideoFrameSlot`) tasks.
- [x] Linux capture: `ashpd` ScreenCast portal + PipeWire frames (CPU buffers; DMA-BUF zero-copy is Phase 5's Stage 2), with PipeWire per-app audio sources.
- [x] Stereo screen/game audio track (Opus `OPUS_APPLICATION_AUDIO`, 256–320 kbps) sent with the stream and mixed with voice ducking.
- [ ] Test AV1 NVENC (needs RTX 40 / Ada or newer) and AV1 QuickSync (needs Intel Arc or Meteor Lake and newer) on real hardware. Verified: VA-API (AMD and Intel), AMF with D3D11VA decode, NVENC H.264/HEVC (including 4:4:4) with CUDA/NVDEC decode (GTX 1070 on Linux), QuickSync H.264/HEVC (Iris Xe on Linux, forced ahead of VA-API, which is otherwise picked first), and the software encoders.
- [x] Verify Windows capture on Windows: Windows Graphics Capture of monitors and windows (with HWND → PID lookup), WASAPI process loopback and system audio, checked on Windows 11 with the `capture_probe` and `app_audio_probe` examples.
- [ ] Linux "System Audio" without Entmoot's own playback (e.g. a virtual sink linked to every app stream except Entmoot's). It is disabled on Linux until then, because the sink monitor would echo the voice call to viewers.
- [x] Codec negotiation: the server relays each voice participant's sanitized `ClientCapabilities` (from `ClientHello`) on `VoiceParticipant`, and the publisher passes the other participants' advertised decoders to `best_codec_for_viewers` when starting a stream.
- [x] Minimal stream UI in `entmoot-app`: Share Screen / Stop Sharing, the voice channel's stream list with Watch / Stop Watching, and a video tile with stats per watched stream.
- [x] Fullscreen for a watched stream: the Fullscreen button or a double-click on the tile; Esc, a double-click or Exit Fullscreen leaves, and so does the stream ending.
- [x] Self-preview of your own share: capture frames downscaled to at most 720p at about 30 fps on a separate worker, converted only while the preview is on screen.
- [ ] Stream UI polish: monitor/window picker on Windows (the app always shares the first monitor, without audio), app-audio picker (sources without a window title show as `Process <pid>`), and an include-audio toggle when watching (always on today).
- [x] Stream quality settings: Settings has a Streaming card with resolution (720p to 4K or the source's own size for screen shares, 720p or 1080p for the camera), framerate and bitrate, saved in `config.toml`. Picking a resolution or framerate sets a matching bitrate. A bitrate change reaches a live stream at once; resolution and framerate apply from its next start.
- [ ] Sync stream audio to video PTS on the viewer.
- [x] Save the ScreenCast portal restore token (`screen_share_restore_token` in `config.toml`), so a share reuses the last shared screen or window without the source picker. Change Source shows the picker again.
- [x] Handle captured window resizes: the WGC frame pool is recreated, and the publisher reopens the encoder at the new size once it has been stable for 250 ms (viewers' decoders follow).
- [ ] Publisher congestion control: lower the bitrate when the uplink queue fills instead of only requesting keyframes.
- [ ] Keep video from delaying voice: a separate media connection on the same UDP port, or SFU egress pacing with priority queues.
- [x] `wgpu` NV12 → RGB (BT.709 limited range) shader widget in Iced (`entmoot-app/src/video_tile.rs`), fed by the `VideoFrameSlot` outside Elm messages; textures are re-uploaded only on a new generation.
- [ ] Downscale large streams cleanly in small tiles (bilinear sampling without mipmaps aliases text when 4K is shown at a fraction of its size).
- [x] Encode pacing on a fixed frame grid: spacing was counted from the end of the previous encode, so an 8 ms encode capped a 60 fps share at 48 fps. The sharing stats now show the capture rate and the average convert / upload / encode time per frame (`screen_encode_bench [WxH]` measures the same offline).
- [x] Multi-threaded colour conversion: `sws_scale_frame` with up to 4 threads (at most half the logical CPUs) per conversion. BGRA → NV12 at 1440p went from 4.1 to 1.3 ms and at 4K from 9.2 to 2.6 ms (32 logical CPUs, `screen_encode_bench`), so 1440p120 fits its 8.3 ms frame budget with room to spare.
- [ ] Milestone: 1440p60 / 4K60 at 15–35 Mbps game streaming with crisp text and per-app audio.

## Phase 5 — Webcams, Polish & Release
- [x] Webcam capture (Media Foundation on Windows, PipeWire Camera portal / V4L2 on Linux). Linux backend not yet compiled/tested on Linux.
- [x] Cleaner UI by default: stream information (format, encoder, frame rates, bitrate and timings on the sharing line, the stream list and video tiles) is hidden unless "Show Stream Information" is turned on in Settings → Streaming. A remote stream still says when it is waiting for a keyframe.
- [x] Multi-tile video grid: balanced Grid and Spotlight + horizontal Filmstrip layouts across watched streams and local previews, plus a resizable popout window (with Always-on-Top and per-window fullscreen).
- [ ] Optional dual-layer simulcast (source + 720p30), with per-viewer layer selection in the SFU.
- [x] Enforce the server egress cap (`max_egress_mbps`, 0 = unlimited): a token bucket in the SFU always sends voice, sends video while budget is left (a viewer skips the rest of a GOP when it runs out, without a PLI), and lets file downloads use only what is left over. A new viewer is refused (`EGRESS_LIMIT`) when the measured stream rates times their viewers, plus audio, would exceed the cap.
- [ ] `sfu_loadtest` example in `entmoot-sfu`.
- [x] Server packaging: static musl `entmoot-server` Docker image, `docker-compose.yml` and a hardened systemd unit (`deploy/`); graceful shutdown on SIGTERM.
- [x] Release workflow: on a `v*` tag, a portable Windows zip (app + server + FFmpeg and MSVC runtime DLLs) and a static Linux server tarball, attached to a draft release. Not yet run on GitHub.
- [x] App log file (`<data dir>/logs/entmoot-app.log`, previous run kept) with logged panics; Windows release builds have no console window.
- [x] Self-update: the app checks the latest GitHub release at startup and every 12 hours (Settings → Updates turns that off), shows a banner, and the Windows package from the release workflow installs the new zip in place after checking it against `SHA256SUMS.txt`, then restarts on request. Running files are renamed aside and deleted on the next start. Other builds link to the release page.
- [ ] Signed updates: sign release packages with a key kept offline and embedded in the app, so a compromised GitHub account or release can't push an update. Today an update is trusted like a manual download (HTTPS and the release's checksums).
- [ ] Packaging, still open: Linux app (AppImage or Flatpak, which must bundle or match FFmpeg 6.1+), Windows installer and code signing (SmartScreen warns today), a published Docker image.
- [x] Docs: self-hosting guide (`docs/self-hosting.md`).
- [ ] Docs: protocol spec and ADRs (`docs/`).
- [ ] Optional Stage 2: Vulkan Video (`gpu-video`) + D3D11/DMA-BUF zero-copy GPU pipeline. Linux VA-API first: PipeWire DMA-BUF with DRM modifiers, imported as VA surfaces and converted to NV12 by VA-API video processing, falling back to CPU buffers if the import fails. Removes the compositor's GPU readback, the capture copy, the CPU conversion and the upload.

## Identity, TLS & Server
- [ ] Store the Ed25519 identity in the OS keyring or an encrypted keyfile (it is a plain 0600 PEM today).
- [ ] Optional 24-word recovery backup for the identity key.
- [ ] Automatic ACME (Let's Encrypt) certificates for domain-hosted servers (loading cert files already works).
- [x] Leave a server (`LeaveServer`): the member drops out of the member list and the client's saved servers, and needs a new invite to come back, which restores the same user. Their messages stay (`users.left_at_ms`). The last owner cannot leave. The server closes the leaver's other connections.
- [x] Remove a saved server without connecting to it (e.g. one that no longer exists): a ✕ beside each saved server in the join view, with a confirm dialog. Refused while connected to it (Leave Server covers that).
- [ ] Full-text message search (SQLite FTS5).
- [ ] Granular Discord-style channel permission bitmasks on top of the Owner/Admin/Member roles.

## Future
- [ ] Music bot
- [ ] Soundboard

# Entmoot TODO

Open roadmap items from [plan.md](plan.md), grouped by topic. Finished work is in the git history.

## Chat
- [ ] Track @mentions on background servers and those received while offline.
- [ ] Message search (SQLite FTS5).
- [ ] Drag-and-drop files on Wayland. Blocked: winit 0.30 has no Wayland file drops.

## Streaming
- [ ] Lower a stream's bitrate automatically when the streamer's upload can't keep up.
- [ ] Share system audio on Linux without Entmoot's own sound, so viewers don't hear the voice call echoed (e.g. a virtual sink linked to every app except Entmoot).
- [ ] Stop downloading a stream's audio while it is muted.
- [ ] Shrink large streams cleanly in small tiles; text looks jagged today (needs mipmaps).
- [ ] Keep Linux screen shares on the GPU from capture to encoder (VA-API), as on Windows.
- [ ] Test on NVIDIA and Intel hardware: AV1 NVENC (RTX 40 or newer), AV1 QuickSync (Arc, Meteor Lake or newer), and GPU input with NVENC on Windows (Stream Stats shows "GPU input").

## Release
- [ ] Signed updates: sign releases with an offline key built into the app, so a compromised GitHub account can't push an update.
- [ ] Linux app package (AppImage or Flatpak, with FFmpeg 6.1+).
- [ ] Windows installer.
- [ ] Windows code signing, to get rid of the SmartScreen warning.
- [ ] Published Docker image for the server.

## Server & identity
- [ ] Private channels, visible only to chosen members. Their files need the same check: today any member can download a file whose hash they know.
- [ ] 24-word recovery backup for the identity key.
- [ ] `sfu_loadtest` example in `entmoot-sfu`.

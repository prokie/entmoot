# AGENTS.md
Be concise.

## Project
Entmoot is a self-hosted voice and chat app (screen sharing later). It has a native Rust desktop client (Iced) and a single-binary server, both talking QUIC over one UDP port. The roadmap and locked-in decisions are in `plan.md`.

- `entmoot-proto` — Protobuf control schema (`proto/entmoot.proto`), binary media headers, `entmoot://` invite URIs, auth signing payload.
- `entmoot-net` — `quinn` transport config, TOFU certificate pinning, length-prefixed Protobuf framing.
- `entmoot-sfu` — in-memory voice rooms and zero-copy datagram fanout.
- `entmoot-server` — server binary: SQLite (`sqlx` migrations), Ed25519 auth and invites, control RPCs, SFU bridge.
- `entmoot-audio` — PipeWire/WASAPI I/O, voice DSP, Opus, jitter buffer, mixer.
- `entmoot-updater` — GitHub release self-updater (HTTPS check, SHA-256 verification, in-place Windows swap & relaunch).
- `entmoot-client-core` — headless client: identity, profiles, sessions, voice engine, and the actor driven by `ClientCommand` / `ClientUpdate`.
- `entmoot-app` — Iced UI.

## Architecture rules
- `entmoot-app` is only a view layer. It talks to the core through `ClientCommand` / `ClientUpdate`; networking, audio and persistence logic belong in `entmoot-client-core` or below.
- The SFU never decodes media. It parses packet headers and forwards `Bytes` unchanged.
- Real-time audio callbacks (PipeWire `process`, WASAPI event loops) never allocate, lock or log. They exchange data with worker threads only through `rtrb` ring buffers and atomics.
- Wire compatibility: never renumber or reuse Protobuf field numbers. Bump `PROTOCOL_VERSION` or `MEDIA_HEADER_VERSION` for incompatible changes.
- Database changes go in a new `crates/entmoot-server/migrations/NNNN_*.sql`. Never edit a migration that has already been applied.

## Verification & Quality Checks
Before considering any task complete, verify that all checks pass cleanly:
- **Clippy:** `cargo clippy --workspace --all-targets -- -D warnings`
- **Tests:** `cargo test --workspace`. The integration tests in `crates/entmoot-server/tests/` start a real server on `127.0.0.1:0`.
- **Format:** `cargo fmt --all`
- **Documentation:** Keep rustdoc comments (`///`, `//!`) on public items and non-obvious code. `cargo doc --workspace --no-deps` must produce no warnings.
- **Platform code:** Windows-only code (`backend/wasapi.rs`, `cfg(target_os = "windows")`) is not compiled on Linux. When you change it, say that it is unverified.

## Commit messages
`git-cliff` (`cliff.toml`) builds user-facing release notes from commit subjects, grouped by the first word.

- **Format:** Imperative, capitalized, no trailing period, ≤72 chars. One change per commit (avoid "and").
- **First word sets the section:**
  - `Add` / `Implement` / `Introduce` / `Show` / `Let` / `Allow` / `Support` → **Added**
  - `Fix` → **Fixed**
  - `Remove` / `Delete` / `Drop` → **Removed**
  - Anything else (`Improve`, `Make`, `Rename`, `Speed up`, …) → **Changed**
- **Excluded housekeeping:** Start with `Update TODO` or `Update AGENTS.md` so `cliff.toml` skips them. Start commits that only change tests with `Test` (e.g. `Test that reused invites are rejected`) for the same reason.
- Preview with `git cliff --unreleased`.

## Logging
Use `tracing`'s `info!` / `warn!` / `error!` / `debug!` with structured fields (e.g. `info!(%user_id, %channel_id, "peer joined voice room")`). Never use `println!`, except for the server CLI's output to the user (invite URIs, fingerprints) in `entmoot-server/src/main.rs`. Adding logs for state changes, endings and refused requests is part of task completion, alongside the checks above.

- **`info!`** — lifecycle and state transitions: server start and shutdown; client connect, auth and disconnect; voice join, leave and switch; voice engine and audio stream start and stop.
- **`warn!`** — refused requests and recoverable surprises: auth rejections, `FORBIDDEN` RPCs, joins to unknown or non-voice channels, audio device failures.
- **`error!`** — invariants violated (bugs).
- **`debug!`** — rejected input (malformed frames or datagrams, unparsable URIs, spoofed track IDs) and per-event details (track registered, stream ended).
- **Nothing (or `trace!`)** — per-packet and per-frame paths: datagram fanout, jitter buffer, mixer, Opus encode/decode, audio worker loops.

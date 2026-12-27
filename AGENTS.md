# AI Agent Instructions

Strict no backward compatibility or legacy code path because it is a private and internal project.

## Project layout

- Backend: Rust (axum + sqlx + aws-sdk-s3) at the repo root (`src/`), one binary `s3player` with `server` and `index` subcommands. Release builds embed the frontend (`build.rs` → `src/assets.rs`).
- Frontend: Vite + React + TypeScript in `frontend/`. Package manager: `bun`.
- P2P core: `crates/s3player-p2p`, a workspace member built with the root package by default. The server uses it to serve over iroh (`src/p2p.rs`); the apps use it through the C interface in `src/ffi.rs`. The Apple app in `../s3player-apple` links it as a static library, declared by hand in `apple/s3player_p2p.h`; the Windows app in `../s3player-windows` loads it as a DLL, declared by hand in its `src/S3Player.Core/Interop/S3PlayerP2PNative.cs`. Change all three together. `./build-apple.sh` builds its xcframework on a Mac, `./build-windows.ps1` its DLL on Windows.
- Architectural doc is in `docs/architecture.md`.

## Validation commands

Run these before reporting a task complete. All must exit clean.

### Backend (run from repo root)

```
cargo clippy --all-targets -- -D warnings
cargo test
```

Rust is kept as `cargo fmt` formats it under `rustfmt.toml`, and CI checks it. A `cargo fmt` reformat alone runs
neither of the above.

When a change touches the indexer, SQL, S3 access, or HTTP behaviour, also run
the end-to-end suite (real binary against Silo S3 + Postgres; needs podman or
docker):

```
./scripts/e2e.sh
```

### Frontend (run from `frontend/`)

```
bun run lint       # biome check (lint + format + import sort)
bun run typecheck  # tsc -b
```

To auto-fix lint/format/import issues: `bun run lint:fix`.

### P2P core for Windows

When a change touches `crates/s3player-p2p`, also build and test it for Windows, on the `windows-ci-build` VM (this machine cannot):

```
pwsh ci/windows/remote.ps1            # ci/windows/ci.ps1 over there: clippy, tests, build-windows.ps1
```

The DLL it leaves there (`dist\windows\s3player_p2p.dll`) is the one `../s3player-windows` builds against with `ci.ps1 -LocalDll`.

## Dev servers

Don't run by default, but if you do need to run, use these commands from the repo root:

```
cargo run -- server                   # backend on :8000 (dev builds don't embed the UI)
cargo run -- index                    # one-shot S3 → Postgres indexer (no server)
cd frontend && bun run dev            # frontend on :5173 (proxies /api and /login → :8000)
```

### Dev stack

To try a client against a real server by hand (the web UI, the Apple app in `../s3player-apple`, or the Windows app in `../s3player-windows`), use the dev stack instead of setting up S3 and Postgres yourself. It needs podman or docker, and ffmpeg.

```
./scripts/dev-stack.sh                # this working tree's server on 127.0.0.1:8010
./scripts/dev-stack.sh --p2p          # and over iroh; prints the endpoint ID
```

It builds the binary, starts Silo S3 and a throwaway Postgres (the ones `scripts/e2e.sh` uses, from `scripts/lib/stack.sh`), seeds a few short playable episodes, indexes them, and serves until Ctrl-C or SIGTERM, which stops everything. It prints the site password (`dev-stack`) and, with `--p2p`, the endpoint ID, which stays the same across runs (`tmp/dev-stack/p2p.key`). The data is new on every run. Run it in the background and stop it when done. For the web UI, `DEV_STACK_PORT=8000` puts it where `bun run dev` proxies to.

## Conventions

- Error handling: `anyhow` for application errors (main, indexer, S3 helpers), `thiserror` for the typed API error (`AppError` in `src/error.rs`), which always renders `{"detail": "..."}`; internal/upstream errors return a generic detail to clients and log the chain.
- Use the async Rust APIs by default.
- P2P is a second transport for the same router, not a second API: nothing is mounted, gated, or answered differently over iroh. The app's bridge (`crates/s3player-p2p/src/client.rs`) only copies bytes.
- API versioning: the server serves one API version, `API_PREFIX` in `src/server.rs` (`/api/v1`); every other `/api/*` path answers 400. Bump it only for a change that breaks existing clients (the old version stops working at once, so update `API_BASE` in `frontend/src/lib/api.ts` and the apps in `../s3player-apple` and `../s3player-windows` with it). A change clients can ignore, such as a new endpoint or response field, stays on the current version. See `docs/architecture.md`.
- Use `tmp/` for temporary files (gitignored).

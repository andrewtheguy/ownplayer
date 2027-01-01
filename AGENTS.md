# AI Agent Instructions

- Strict no backward compatibility or legacy code path no matter what.

- Manual DB Migration only with scripts outside of code base, no automatic migrations on code run

- This project is optimized for self-hosted S3-compatible storage without API charges, like [Garage](https://garagehq.deuxfleurs.fr/) or [Ceph](https://ceph.io/). It lists and fetches objects freely: every index run lists each station and reads every metadata sidecar, and chapter summaries are listed and fetched on each request. That may cost a lot on commercial providers that charge per request, like AWS S3. Do not add caching, batching, or complexity only to save S3 requests; do it when it makes something faster or simpler.

- This project is tailored to self-hosted environments: the storage (S3-compatible only, so far) might not always be online and might be cold storage that is slow to answer, and a public endpoint for the storage or the server is not always available. Do not make anything depend on the storage that can do without it, take storage that is away for storage that is empty, or need a client to reach the storage directly. See [Environment](docs/architecture.md#environment).

## Project layout

- Backend: Rust (axum + sqlx + aws-sdk-s3) in `crates/ownplayer-server`, one binary `ownplayer` with `server` and `index` subcommands. Release builds embed the frontend (`build.rs` → `src/assets.rs`).
- Frontend: Vite + React + TypeScript in `frontend/`. Package manager: `bun`.
- Shared core: `crates/ownplayer-core`, what the server and its clients have in common: the API version (`API_PREFIX`) and the iroh transport (`src/p2p.rs`, `src/p2p/`). Nothing only one side needs goes in it, dependencies included. Its `tls-ring` and `tls-aws-lc-rs` features pick the crypto library, one per binary: ring in the apps, aws-lc in the server. The server uses it to serve over iroh (`crates/ownplayer-server/src/p2p.rs`); the desktop client links it directly; the iOS app in `../ownplayer-ios` uses it through the C interface in `src/ffi.rs`, linked as a static library and declared by hand in `apple/ownplayer_p2p.h`. Change the two together, and the app's call sites with them. `./build-apple.sh` builds its xcframework on a Mac.
- Desktop client: `crates/ownplayer-desktop`, the player for macOS, Windows and Linux: Rust with a Slint window. It is five crates, so that a change builds again only what it touches: the app (`ownplayer-desktop`: the screens' model, start-up, packaging) over `ownplayer-desktop-window` (`ui/*.slint`), `ownplayer-desktop-client` (API, sign-in, player session) and `ownplayer-desktop-audio` (decoding, sound output, media keys), which do not depend on each other, and `ownplayer-desktop-base` under all of them. The root `Cargo.toml` is the workspace alone; versions of what several crates use are in its `[workspace.dependencies]`. The desktop client's crates are workspace members but not default ones, so the commands below neither build them nor need their system libraries (`libasound2-dev`, `libavcodec-dev`, `libclang-dev`, `libfontconfig1-dev`, `libpipewire-0.3-dev`, `libxkbcommon-dev` on Linux). See `docs/desktop.md`.
- Architectural doc is in `docs/architecture.md`.
- What is planned but not started is in `docs/roadmap.md`.

## Client priority

The desktop client (`crates/ownplayer-desktop`) comes before the web frontend (`frontend/`). Client features and improvements go to the desktop client first, and the web frontend does not need to be in sync with it: do not port a desktop change to the web frontend, or hold one back because the web frontend lacks it, unless asked to.

## Validation commands

Run these before reporting a task complete. All must exit clean.

### Backend (run from repo root)

```
cargo clippy --all-targets -- -D warnings
cargo test
```

Rust is kept as `cargo fmt` formats it under `rustfmt.toml`, and `rust-format.yml` checks it. A `cargo fmt` reformat alone runs
neither of the above.

When a change touches the indexer, SQL, S3 access, or HTTP behaviour, also run
the end-to-end suite (real binary against Silo S3 + Postgres; needs podman or
docker):

```
./scripts/e2e.sh
```

### Desktop client (run from repo root)

Only when a change touches `crates/ownplayer-desktop*`, or the shared core (`crates/ownplayer-core`). Run them locally, on Linux: that is enough before merging, unless the change is specific to another platform (below).

```
cargo clippy -p 'ownplayer-desktop*' --all-targets --features test-driver -- -D warnings
cargo test -p 'ownplayer-desktop*'
```

When it touches what the user sees or hears (the window, playback, sign-in, the player session), also run the scenarios: the real window against the dev stack, by URL and over P2P (needs python3, and Xvfb on Linux without a display):

```
./scripts/desktop/e2e.sh
```

`docs/desktop.md` says how to run them on a Mac or Windows VM.

Run the two commands on another platform as well only when the change is specific to it: code or dependencies under its `cfg` (`target_os = "macos"`, `windows`), or how the app uses that system's keychain, media keys or sound device.

- macOS: `./ci/unix/remote.sh -H macvm` copies this working tree to macvm, runs `ci/unix/ci.sh` there, and keeps the build's dependencies in the restic cache (the driver is `../devtools/ci/unix/remote.sh`).
- Windows: `pwsh ci/windows/remote.ps1` does the same on the Windows VM (`windows-ci-build`) with `ci/windows/ci.ps1`. The VM runs on the same physical machine as the Linux box: never run it in parallel with a build or test on Linux, but one after the other.

GitHub runs none of these checks by itself: `ci.yml` (the desktop client on Linux and Windows, among others), `rust-format.yml` and `desktop-macos.yml` (the first two commands on the self-hosted `macvm` runners, from `main` only) are all started by hand.

### Frontend (run from `frontend/`)

```
bun run lint       # biome check (lint + format + import sort)
bun run typecheck  # tsc -b
```

To auto-fix lint/format/import issues: `bun run lint:fix`.

## Dev servers

Don't run by default, but if you do need to run, use these commands from the repo root:

```
cargo run -- server                   # backend on :8000 (dev builds don't embed the UI)
cargo run -- index                    # one-shot S3 → Postgres indexer (no server)
cd frontend && bun run dev            # frontend on :5173 (proxies /api and /login → :8000)
cargo run -p ownplayer-desktop         # the desktop client
```

### Dev stack

To try a client against a real server by hand (the web UI, the desktop client, or the iOS app in `../ownplayer-ios`), use the dev stack instead of setting up S3 and Postgres yourself. It needs podman or docker, and ffmpeg.

```
./scripts/dev-stack.sh                # this working tree's server on 127.0.0.1:8010
./scripts/dev-stack.sh --p2p          # and over iroh; prints the endpoint ID
```

It builds the binary, starts Silo S3 and a throwaway Postgres (the ones `scripts/e2e.sh` uses, from `scripts/lib/stack.sh`), seeds a few short playable episodes, indexes them, and serves until Ctrl-C or SIGTERM, which stops everything. It prints the site password (`dev-stack`) and, with `--p2p`, the endpoint ID, which stays the same across runs (`tmp/dev-stack/p2p.key`). The data is new on every run. Run it in the background and stop it when done. For the web UI, `DEV_STACK_PORT=8000` puts it where `bun run dev` proxies to.

## Conventions

- Error handling: `ownplayer-core` is a library, so its functions return typed `thiserror` errors, never `anyhow` (which is not a dependency of it): one error type per operation, `#[non_exhaustive]`, with the cause as its `source` and not repeated in its message. The server and the desktop client are applications: `anyhow` where an error is only reported, `thiserror` where a caller branches on it. In the server that is `anyhow` for application errors (main, indexer, S3 helpers), `thiserror` for the typed API error (`AppError` in `crates/ownplayer-server/src/error.rs`), which always renders `{"detail": "..."}`; internal/upstream errors return a generic detail to clients and log the chain.
- Use the async Rust APIs by default.
- P2P is a second transport for the same router, not a second API: nothing is mounted, gated, or answered differently over iroh. The app's bridge (`crates/ownplayer-core/src/p2p/client.rs`) only copies bytes.
- API versioning: the server serves one API version, `API_PREFIX` in `crates/ownplayer-core/src/lib.rs` (`/api/v1`), which the desktop client uses too; every other `/api/*` path answers 400. Bump it only for a change that breaks existing clients (the old version stops working at once, so update `API_BASE` in `frontend/src/lib/api.ts` and the iOS app in `../ownplayer-ios` with it). A change clients can ignore, such as a new endpoint or response field, stays on the current version. See `docs/architecture.md`.
- Use `tmp/` for temporary files (gitignored).
- A release is made by the `Release` workflow or, when GitHub Actions is down or has no runner, by `./scripts/publish-release.sh`, which builds the same assets and image on our own machines and publishes them, a prerelease from any branch but `main` (`--build-only` only builds). What each target builds is in `.github/workflows/release.yml` for the one and in `ci/unix/release.sh` and `ci/windows/ci.ps1 -Package` for the other: change them together. `docs/desktop.md` has the notarization profile it needs.
- Use the shared scripts of the sibling repo `../devtools` instead of writing one here, through thin wrappers that hold no logic (`ci/unix/remote.sh`, `ci/windows/remote.ps1`, `scripts/publish-release.sh`), with this repo's values in `.devtools.conf`. Fix or extend a shared script there, not here: other repos use it too.
- Desktop client crates: new code goes in the crate whose other code changes with it, and `-window`, `-client` and `-audio` never depend on each other. What two of them need goes in `ownplayer-desktop-base`, and nothing else does: a change there builds all of them again. All but `ownplayer-desktop` stay at version `0.0.0`, or each release would build them again. See [What a change builds](docs/desktop.md#what-a-change-builds).
- Desktop client: the window decides nothing. `ownplayer-desktop-window` (`ui/*.slint`) shows a `ViewState` and sends `Command`s; what to show and what a control does is in `src/model/` of `ownplayer-desktop`, where it is tested without a window. Every control gets an `accessible-id` (the tests find it by that), an accessible label, and a way to reach it from the keyboard; shortcuts are the `KeyBinding`s in `ui/app.slint`, listed in `docs/desktop.md`. Its look is one system: text sizes, gaps, corners and colours are the tokens of `ui/theme.slint`, never literals, the parts are those of `ui/widgets.slint`, and labels are in sentence case (see [The window's look](docs/desktop.md#the-windows-look)).
- The version of a release, of the server and of the desktop client, is `[workspace.package]` in the root `Cargo.toml`.

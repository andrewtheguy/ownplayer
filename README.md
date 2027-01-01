# OwnPlayer

A self-hosted personal media player that works seamlessly across devices.

Today it plays radio recordings kept in S3-compatible storage, behind a
password. Episodes are indexed from S3 — the indexer treats
`{audio_key}.metadata.json` sidecar files as the anchor (skipping any whose
audio file is missing) and reads chapter info from those sidecars. Playback
position is persisted to Postgres so reloading or returning later resumes where
you left off. Only one tab/device can be in active player mode at a time —
opening a new player displaces the previous one.

It ships as a single Rust binary with the React frontend embedded.

## Made for self-hosting

OwnPlayer is tailored to a server and storage you run yourself, where neither
can be counted on the way a cloud service can:

- **The storage may not always be online.** S3-compatible storage, the only kind
  supported so far, can be on a machine that is sometimes off. The server starts
  and the recordings can be browsed without it, as what the indexer found and
  your positions are in Postgres. Only what is read from the storage has to wait
  for it: audio that is not on the device yet, chapter summaries, uploads and
  indexing.
- **It may be cold storage**, such as hard drives that spin down and take a while
  to answer. An archive class that needs a restore request first, such as S3
  Glacier Flexible Retrieval, is not supported.
- **There may be no public endpoint.** The storage only has to be reachable from
  the server, as audio goes through the server. The server itself can stay on a
  private network or a VPN, or be reached by the apps over
  [P2P](#p2p-alpha), with no public address or open port. The web UI needs HTTPS
  or `localhost` on a private network too (see [Usage](#usage)).

See [the architecture doc](docs/architecture.md#environment) for what this means
for each part.

## Configuration

Every setting is read from the environment (a `.env` in the working directory
works) or the matching command-line flag (`ownplayer server --help`):

| Variable                | Purpose                                |
| ----------------------- | -------------------------------------- |
| `S3_ENDPOINT`           | S3-compatible endpoint URL             |
| `S3_BUCKET`             | Bucket containing the recordings       |
| `S3_REGION`             | Region for the S3 client               |
| `S3_ACCESS_KEY_ID`      | S3 access key                          |
| `S3_SECRET_ACCESS_KEY`  | S3 secret key                          |
| `DATABASE_URL`          | Postgres URL (`postgres://…`)          |
| `SITE_PASSWORD`         | Single password protecting the app (`server` only) |
| `SERVER_HOST`           | Bind address (default `127.0.0.1`)     |
| `SERVER_PORT`           | Bind port (default `8000`)             |
| `RUST_LOG`              | Log filter (default `info`, with iroh's own logging at `warn`) |

S3 requests use path-style addressing.

### Uploads

The web UI and the desktop client can also take audio files of your own: upload
them, play them, and delete them again. They go to a bucket the server writes to, apart from the
recordings' one, which it only reads. Uploads are off until the bucket is set
(`server` only):

| Variable                       | Purpose                                 |
| ------------------------------ | --------------------------------------- |
| `UPLOADS_S3_BUCKET`            | Bucket for uploads; turns them on       |
| `UPLOADS_S3_ENDPOINT`          | S3-compatible endpoint URL              |
| `UPLOADS_S3_REGION`            | Region for the S3 client                |
| `UPLOADS_S3_ACCESS_KEY_ID`     | S3 access key                           |
| `UPLOADS_S3_SECRET_ACCESS_KEY` | S3 secret key                           |
| `UPLOADS_S3_FOLDER`            | Folder uploads go under (default `uploads`) |

With the bucket set, all but the folder are required. The key needs to list
the bucket and to get, put and delete its objects. The bucket needs no CORS
rules: files go through the server.

A file is stored as `<folder>/yyyy/mm/dd/hhmmss-<filename>`, in UTC. The types
taken are `.m4a` (AAC), `.ogg` (Opus) and `.mp3`, up to 5 GB each. The first
1,000 uploads S3 returns are listed, which are the oldest; with more than that a
warning says that the newest are not shown. Objects of any other type are left
out: version 0.2.0 also took `.m4b`, `.aac`, `.opus`, `.flac` and `.wav`, and
such uploads can only be deleted from the bucket itself after an update.

A reverse proxy in front of the server must let large request bodies through:
nginx refuses more than 1 MB unless `client_max_body_size` is raised.

### Postgres

For Postgres you can either set `DATABASE_URL` directly or supply the discrete
pieces (useful when injecting from a Kubernetes ConfigMap/Secret); if
`DATABASE_URL` is unset or empty, all five of the following are required:

| Variable            | Purpose                       |
| ------------------- | ----------------------------- |
| `POSTGRES_HOST`     | Postgres host                 |
| `POSTGRES_PORT`     | Postgres port                 |
| `POSTGRES_USER`     | Postgres user                 |
| `POSTGRES_PASSWORD` | Postgres password             |
| `POSTGRES_DATABASE` | Postgres database name        |

Both subcommands create the tables on startup; there is no separate migration
step. Run the indexer to populate `shows` and `episodes` from S3.

## Usage

```
ownplayer server                 # serves on http://127.0.0.1:8000
ownplayer index                  # one-shot S3 → Postgres indexer
ownplayer index --overwrite      # also rewrite already-indexed episodes from their sidecars
```

The web UI requires a secure context: reach it over HTTPS (a TLS-terminating
reverse proxy), at `http://localhost`, or through an SSH tunnel to localhost.
A LAN address over plain HTTP is refused, because the player caches the
playing episode in browser storage that only secure contexts get.

The Docker image defaults `SERVER_HOST=0.0.0.0` so the container is reachable;
its command is `ownplayer server`, overridable at run time (e.g. `ownplayer index`).

## Apps

Besides the web UI the server embeds, there are two native players:

- The **desktop client** for macOS, Windows and Linux, in this repository
  (`crates/ownplayer-desktop*`, Rust with a [Slint](https://slint.dev) window).
  Each release has its `.dmg` (signed and notarized), its `.msi`, and a `.deb`
  for Debian 13 and for Ubuntu 26.04. See [docs/desktop.md](docs/desktop.md).
- The [iOS app](https://github.com/andrewtheguy/ownplayer-ios).

## P2P (alpha)

The apps can reach the server without a public URL. With `--p2p`, the server also listens on
[iroh](https://www.iroh.computer): the app dials the server's endpoint ID, and
the two connect directly where the networks allow it and through a public relay
otherwise. Nothing has to be opened, forwarded or given a hostname. The web UI
is unaffected and still needs the HTTP listener.

```
ownplayer p2p-keygen             # prints P2P_SECRET_KEY and the endpoint ID it belongs to
ownplayer server --p2p           # with P2P_SECRET_KEY set; logs the endpoint ID at startup
```

| Variable         | Purpose                                                        |
| ---------------- | -------------------------------------------------------------- |
| `P2P_ENABLED`    | `true` to serve over iroh as well (same as `--p2p`)            |
| `P2P_SECRET_KEY` | The server's iroh key, from `ownplayer p2p-keygen`. Required with P2P: the endpoint ID is derived from it, so it must stay the same across restarts |
| `P2P_PORT`       | Fixed UDP port (IPv4 and IPv6) instead of a random one, for a firewall rule or port forward that makes direct connections more likely |

In the app, choose **P2P** on the sign-in screen and enter the endpoint ID and
the site password. Sign-in is the same as over a URL: the password is exchanged
for the same bearer token. The endpoint ID is an address, not a secret:
anyone who has it can reach the sign-in, as with a URL, so the password is
still what protects the server.

The server needs outbound internet access, to register with n0's public relays
and address lookup. It also announces itself over mDNS, for a client on the
same network to find it with no relay, as the desktop client does; iOS does not
allow an app mDNS without a special entitlement, so the iOS app always uses
the address lookup.
In a container, mDNS only works with host networking.

## Development

Requires Rust, [Bun](https://bun.sh), and `clang` + `mold` (see
`.cargo/config.toml`).

```
cd frontend && bun install      # first time only
cargo run -- server             # backend on :8000
cd frontend && bun run dev      # UI on http://localhost:5173, proxies /api and /login → :8000
```

Dev builds do not embed the UI; open the Vite dev server instead. `cargo build
--release` runs `bun run build` from `crates/ownplayer-server/build.rs` and embeds the result
(`OWNPLAYER_EMBED_FRONTEND=1` forces that in a dev build;
`OWNPLAYER_PREBUILT_FRONTEND=<dir>` embeds an already-built bundle).

Checks: `cargo clippy --all-targets -- -D warnings`, `cargo test`, and in
`frontend/` `bun run lint` and `bun run typecheck`.

End-to-end tests (`crates/ownplayer-server/tests/e2e.rs`) run the real binary against a
[Silo](https://github.com/pgsty/silo) S3 server and Postgres:

```
./scripts/e2e.sh                # needs podman or docker for Postgres
./scripts/e2e.sh player         # only tests matching "player"
./scripts/e2e.sh --coverage     # unit + e2e coverage report (cargo-llvm-cov)
```

The script downloads Silo into `tmp/tools`, starts it and a throwaway
Postgres container, and tears both down afterwards. Set
`OWNPLAYER_E2E_DATABASE_URL` to use an existing Postgres instead (its user
must be able to create databases).

To try the web UI or an app against a real server without setting one
up, `./scripts/dev-stack.sh` serves this working tree on `127.0.0.1:8010`
against the same Silo and Postgres, with a few playable episodes indexed
(`--p2p` also serves over iroh and prints the endpoint ID). It needs ffmpeg as
well, prints the site password, and stops everything on Ctrl-C. For the web
UI, run it with `DEV_STACK_PORT=8000`, where `bun run dev` expects the backend.

## Releases

Releases are cut manually: bump `version` under `[workspace.package]` in
`Cargo.toml` (the server's and the desktop client's), run `cargo check`
so `Cargo.lock` picks it up, commit both, merge to `main`,
then run the **Release** workflow (`.github/workflows/release.yml`) from the
Actions tab. It derives the tag from `Cargo.toml` (`0.0.1` → `v0.0.1`), builds
the frontend once, builds the server for Linux and macOS
(`ownplayer-server-linux-amd64.gz`, `ownplayer-server-linux-arm64.gz` and
`ownplayer-server-macos-arm64.gz`; after `gunzip`, `chmod +x`), publishes it as a GitHub release together with the desktop client
(`ownplayer-desktop-client-macos-arm64.dmg`, signed and notarized,
`ownplayer-desktop-client-windows-amd64.msi`, and
`ownplayer-desktop-client-<suite>-<arch>.deb` for `trixie` and `resolute` on
`amd64` and `arm64`; see [docs/desktop.md](docs/desktop.md))
and the iOS app's P2P core
(`libownplayer-apple.xcframework.zip`, see `build-apple.sh`), and pushes
multi-arch images to `ghcr.io/andrewtheguy/ownplayer`. Dispatching from a branch other than `main`
marks the release as a prerelease and skips the `latest` image tag.

The run starts by checking the macOS signing certificate and notarization key
with Apple, so a bad one stops it before anything is built.

The macOS server, macOS desktop and iOS core builds run on the organization's self-hosted `macvm` runners by
default. Pick `mac_runner` = `macos-latest` when starting the run to use
GitHub's Macs instead: when the self-hosted runners are down, and for a run
from a branch other than `main`, which the `macvm` runner group does not serve.

`./build-linux-debs.sh` builds the desktop client's `.deb`s into `dist/linux/`.

## Auth

Visit `/login` and enter `SITE_PASSWORD`. An HMAC token is set as the
`ownplayer_auth` httponly browser-session cookie. All `/api/v1/*` endpoints except
`/api/v1/auth/login` require the cookie (or `Authorization: Bearer <token>`, with
the token from `POST /api/v1/auth/login`); UI routes redirect to `/login?next=…`
and the SPA redirects there automatically on a 401.

The server serves one API version at a time, currently `/api/v1`. Any other
`/api/*` path answers 400, so a client built for another version stops working
until it is updated. The version only moves for a change that breaks existing
clients; see `docs/architecture.md`.

## Player behaviour

- **Resume**: every ~10s while playing (and on pause / ended) the player
  POSTs the current position to `/api/v1/player/episodes/{id}/progress`. On
  reload, the saved position is fetched and applied once audio metadata is
  ready.
- **Single session (global)**: opening a player page is read-only and does
  not claim the active player session. The user must explicitly choose
  *Take over playback*, which claims a session token via
  `/api/v1/player/session/claim`. The token is held in memory in the tab and
  sent as `X-Player-Session` on every write. A new claim displaces the
  previous one; the displaced tab pauses on its next write or validate-ping
  and disables playback controls until the user explicitly takes over again.
- **Lock screen and headset controls**: while the tab is the active player,
  the OS media controls show the show, date and artwork, and support
  play/pause, scrubbing, and skipping 15s back or 30s forward.
- **Home page** (`/`) shows what was listened to: favorite shows,
  *Continue listening* (in-progress, not completed, position more than 30s
  before the end) and *Recently Completed* (history). Each is hidden when
  empty. The stations are on their own page (`/stations`), linked from the
  header.

## License

MIT — see [LICENSE](LICENSE).

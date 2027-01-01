# Architecture

OwnPlayer is a single Rust binary: an axum server with a JSON API, the React SPA embedded at build time, and a single password gate in front of both. Audio files live in S3; episode metadata, chapters, and per-episode playback state live in Postgres. A one-shot `index` subcommand walks the bucket and idempotently populates Postgres. This document is a map for new contributors; for runbook-style usage, see the README.

## Environment

OwnPlayer is tailored to self-hosting. Its storage, which so far means an S3-compatible store, might not always be online and might be cold, and there might be no public endpoint for the storage or the server. A change should hold up under all three.

- **Storage that is offline** — the server contacts S3 only when a request needs it, so it starts and keeps running without it. Browsing, favorites, the player session, and episode positions need Postgres alone. Episode audio, chapter summaries, and uploads (listing, playing, adding and deleting them, and saving a position in one) need the storage, and answer 502 when it cannot be reached. The desktop client and the iOS app download an episode whole before playing it, and the web UI downloads it alongside the stream and switches to that copy the next time it is paused; from the copy on the device, playback no longer depends on the storage. An index run that cannot list the bucket fails, and one that cannot fetch every sidecar or finds no station skips the soft-delete, so storage that is away does not empty the catalog.
- **Storage that is cold** — hard drives that spin down can take a while to answer the first request. The S3 client waits up to 60s for data and makes up to 3 attempts; the exception is the check that an upload exists before its position is saved, which gives up after 5s. The indexer fetches one sidecar at a time, which suits hard drives. Archive classes whose objects must be restored before they can be read (S3 Glacier Flexible Retrieval, for one) are not supported: nothing asks for a restore.
- **No public endpoint** — clients never need to reach the storage: audio and uploads go through the server. Only the presigned `audio_url` points at `S3_ENDPOINT` itself, so it is of use only to a client that can reach that address, and no client here uses it. The server needs no public address either: the apps can reach it over [P2P](#p2p-alpha).

## Stack

- **Backend**: Rust 2024, axum, sqlx (Postgres, runtime-checked queries), aws-sdk-s3, clap. Chapter info comes from per-episode `.metadata.json` sidecar objects in S3 (no ffprobe / ffmpeg).
- **Frontend**: React + TypeScript, Vite, TailwindCSS, react-router, Biome.
- **Storage**: S3-compatible object store for audio (path-style requests); Postgres for everything else.
- **Tooling**: `cargo` (clippy with `-D warnings`), `bun` for JS, `biome` + `tsc -b` for frontend checks.

## Backend

### Structure

The backend is the crate `crates/ownplayer-server`, with one module per concern (the paths below are from there unless they say otherwise); the frontend is a separate Vite app that release builds embed into the binary. A second workspace crate, `crates/ownplayer-core`, holds what the server and its clients share, the API version and the iroh transport, and nothing only one of them needs; `crates/ownplayer-desktop` and the `crates/ownplayer-desktop-*` under it are the desktop client for macOS, Windows and Linux ([desktop.md](desktop.md)), a client of the JSON API like any other.

- **Startup and configuration** — loads `.env`, parses the CLI, connects Postgres, builds the S3 client (which contacts nothing yet), and dispatches to `server`, `index` or `p2p-keygen`. Every setting is a flag with an env-var fallback (`SERVER_HOST`, `S3_*`, `UPLOADS_S3_*`, `DATABASE_URL` / `POSTGRES_*`, `SITE_PASSWORD`, `P2P_*`).
- **Database** — pool construction (`DATABASE_URL` or discrete `POSTGRES_*` pieces) and `IF NOT EXISTS` schema bootstrap.
- **S3 access** — client construction (timeouts, retries, checksums only when required, path-style), paginated and single-page listing, whole-object fetch, error-code helper.
- **HTTP server** — shared state, the route table nested under the API version prefix, extractors with JSON 422 rejections, bind and graceful shutdown.
- **P2P (alpha)** — the iroh endpoint and the listener that hands its streams to the same router; the transport itself, and the app's side of it, are in the workspace crate `crates/ownplayer-core`.
- **Errors** — one typed API error rendered as a status and `{"detail": "..."}`; 500/502 hide the error chain from clients and log it.
- **Auth** — token derivation, the site-password gate middleware, the `/login` HTML form, and the JSON login endpoint.
- **Catalog** — the browse hierarchy, episode detail, and favorites (queries and handlers).
- **Audio** — the stream proxy with `Range` forwarding, and the presigned URL.
- **Uploads** — the uploads bucket: list, upload, stream, delete, and the saved positions.
- **Chapter summaries** — summary prefix derivation, listing, and concurrent fetch.
- **Player** — single-session claim/validate, progress writes, and the recent / in-progress rows.
- **Indexer** — the S3 → Postgres walk, and sidecar parsing: `show.{name,title,date,start,end}` and chapter normalization.
- **Static assets** — the embedded SPA (release) or a pointer to the Vite dev server (dev).

### Entry

`ownplayer server` connects the pool, bootstraps the schema, builds the S3 client, and binds `$SERVER_HOST:$SERVER_PORT`. Missing required settings fail at argument parsing, before anything connects. With `--p2p` it also binds an iroh endpoint and serves the same router on it; `--p2p` without a valid `P2P_SECRET_KEY` fails before anything connects. `ownplayer index [--overwrite]` runs the indexer once and exits. `ownplayer p2p-keygen` prints a new P2P key and its endpoint ID, and needs no settings. SIGINT/SIGTERM stop the server gracefully, both listeners together.

### Auth gate

`auth::site_password_gate` is middleware over every route, including the SPA fallback:

- `/login` — always allowed (the internal HTML form).
- `/api/v1/*` — require either the `ownplayer_auth` HMAC cookie or an `Authorization: Bearer <token>` header; unauthenticated → 401 `{"detail": "unauthenticated"}`. Exempt: `/api/v1/auth/login`.
- Everything else (SPA routes and assets) — unauthenticated → 303 redirect to `/login?next=…`.

The auth token is a deterministic HMAC-SHA256 value keyed by the shared site password over a fixed message. Browsers receive it as a browser-session cookie from the HTML form at `/login`; non-browser clients (mobile apps, CLIs, scripts) obtain the same token by `POST /api/v1/auth/login` with `{"password": "..."}` and present it as a bearer token. There is no per-user identity, and the token does not expire unless `SITE_PASSWORD` rotates. Comparisons are constant-time.

For standalone native, mobile, desktop, or CLI clients the JSON API is sufficient without CORS: authenticate with `/api/v1/auth/login`, send the bearer token, use the browse/detail/player endpoints for metadata and playback state, and either the proxied audio stream or the presigned audio URL for media.

### P2P (alpha)

`ownplayer server --p2p` makes the server reachable by an iroh endpoint ID as well as by its HTTP address, so a client needs no public URL for it. It is off by default, and only the apps use it (the desktop client in `crates/ownplayer-desktop`, the iOS app in `../ownplayer-ios`); the web UI is served over HTTP as before.

- **Transport** — one iroh connection (QUIC, ALPN `ownplayer/http/1`) per client; every bi-directional stream on it is one plain HTTP/1.1 connection. The server feeds accepted streams to axum through a custom `axum::serve::Listener` (`p2p::P2pListener`) and serves them the same `server::router` as the TCP listener. The ALPN names this framing and changes with it; the API version stays in the request path.
- **Auth** — unchanged, because the router is: `POST /api/v1/auth/login` with the site password, then the bearer token. Nothing in the P2P path authenticates a client. The app makes its iroh key when it signs in and keeps it, with the token, until it signs out, so there is no key to set up and none made again at each start; it identifies nobody and is not a secret to guard. The endpoint ID is an address, as a URL is: knowing it gets a client as far as the password gate.
- **Identity** — the server's endpoint ID is the public half of `P2P_SECRET_KEY`, which therefore has to be set and kept. A client dials it and never accepts connections itself.
- **Finding each other** — the server uses iroh's n0 preset: it registers with n0's public relays, publishes its relay address to n0's DNS, and announces itself over mDNS. A client resolves the endpoint ID through n0's DNS, and one started with `ClientConfig::mdns` also looks on the local network over mDNS. The desktop client does that; the iOS app does not: iroh's mDNS sends raw multicast, which iOS refuses without the `com.apple.developer.networking.multicast` entitlement, so the dependency is compiled out there. Connections start on the relay and move to a direct path when hole punching succeeds; `P2P_PORT` fixes the server's UDP port for a firewall rule.
- **The app's side** — `crates/ownplayer-core/src/p2p/client.rs`: a loopback TCP listener on a random port, each of whose connections is copied onto a stream of its own. The app's HTTP stack talks to `http://127.0.0.1:<port>` and is otherwise unchanged. The iroh connection is made on demand and replaced when it dies; while the server cannot be reached, local connections are closed unanswered, which the app sees as a transport error. The bridge copies bytes and checks nothing, and any process on the device can connect to it, which gives that process what it would have over a URL: the sign-in.
- **Status** — `GET /api/v1/status` gives the endpoint ID, which the web UI's status page shows for copying into the app. The app's own status sheet shows how its connection reaches the server: `Session::snapshot` (`crates/ownplayer-core/src/p2p/paths.rs`) lists the connection's open paths, each direct or through a relay, with the one traffic goes over marked. With them comes how long the connection has been up, or how long the last one that ended was. The paths are read when asked for; all that watches a connection is one task waiting for it to close, so that its time ends then and not when somebody next looks.
- **Packaging** — the desktop client depends on the crate directly. For the iOS app `build-apple.sh` builds it as a static library with a C interface (its `src/ffi.rs`, compiled for iOS alone and declared by hand in `apple/ownplayer_p2p.h`), for iOS and the iOS Simulator into `dist/apple/libownplayer-app.xcframework`; the release workflow publishes that as `libownplayer-apple.xcframework.zip`, which the app pins by URL and checksum.

### Public API

`/api/v1/*` is the public API; everything else (`GET`/`POST /login`) is internal. Errors are always `{"detail": "..."}`. Malformed path/query/body values are 422; unknown `/api/v1/*` paths are a JSON 404.

#### Versioning

The API is versioned by path, and the server serves exactly one version: `API_PREFIX` in `crates/ownplayer-core/src/lib.rs`. Every route is nested under it, and `server::api_version_gate`, the outermost middleware, answers any other `/api/*` path — an older version, a newer one, or no version at all — with 400 `{"detail": "unsupported api version, this server serves /api/v1"}`, before the auth gate, so an incompatible client is told so whether or not it is signed in. Nothing else in the API answers 400 (malformed input is 422), so clients recognise a version mismatch by the status alone. There is no negotiation and no overlap: once the server moves to `/api/v2`, `/api/v1` stops working.

- **Bump the version** only for a change that breaks existing clients: removing or renaming an endpoint or field, changing a field's type or meaning, a new required input, or changed status codes or auth.
- **Keep the version** for a change existing clients can ignore: a new endpoint, a new optional parameter, or a new response field.

Clients hold the version in one place and move with the server: the desktop client uses the same `API_PREFIX`, and the others have their own, `API_BASE` in `frontend/src/lib/api.ts` (the web UI ships inside the binary, so it always matches) and `APIClient.apiBase` in the iOS app; the apps report a 400 as a version mismatch.

| Method & path | Auth | Purpose |
| --- | --- | --- |
| `POST /api/v1/auth/login` | none | `{"password"}` → `{"token"}`; 401 `wrong_password` |
| `GET /api/v1/status` | site | `{"version", "p2p_endpoint_id", "uploads_enabled"}`: the server's version, its iroh endpoint ID (`null` without `--p2p`), and whether it has an uploads bucket |
| `GET /api/v1/shows/stations` | site | Stations with show counts |
| `GET /api/v1/shows/stations/{station}/shows` | site | Shows of a station with episode counts and favorite flag |
| `GET /api/v1/shows/favorites` | site | Favorite shows, latest-aired first |
| `GET /api/v1/shows/{show_id}` | site | Show detail; 404 if missing |
| `POST`/`DELETE /api/v1/shows/{show_id}/favorite` | site | Idempotent favorite toggle; POST 404s for a missing show |
| `GET /api/v1/shows/{show_id}/recent-episodes?limit=` | site | Latest episodes (default 20, 1–50) with play state |
| `GET /api/v1/shows/{show_id}/months` | site | (year, month) buckets with counts |
| `GET /api/v1/shows/{show_id}/months/{year}/{month}/episodes` | site | Episodes of a month, with chapters and play state |
| `GET /api/v1/shows/episodes/{episode_id}` | site | Episode detail with chapters and parent show |
| `GET /api/v1/shows/episodes/{episode_id}/audio` | site | Audio stream proxy (see below) |
| `GET /api/v1/shows/episodes/{episode_id}/audio_url` | site | Presigned S3 URL (1h) for direct fetch; 502 if presigning fails |
| `GET /api/v1/shows/episodes/{episode_id}/chapter_summaries` | site | Per-chapter markdown summaries, 1-based `index`; 502 if listing fails |
| `POST /api/v1/player/session/claim` | site | Issue a new session token, displacing the previous one |
| `POST /api/v1/player/session/validate` | site + session | 200 while the token owns the session |
| `GET /api/v1/player/episodes/{episode_id}/progress` | site | Saved position (zeros/false when none) |
| `POST /api/v1/player/episodes/{episode_id}/progress` | site + session | `{position_ms, duration_ms?, completed?}`; 404 for a missing episode |
| `DELETE /api/v1/player/episodes/{episode_id}/progress` | site + session | Drop play state (idempotent) |
| `GET /api/v1/player/recent-completed?limit=` | site | Completed episodes (default 10, 1–50) |
| `GET /api/v1/player/in-progress?limit=` | site | Resumable episodes (default 10, 1–50) |
| `GET /api/v1/uploads` | site | `{"uploads": [{"key", "filename", "uploaded_at", "position_ms", "duration_ms", "completed", "last_played_at"}], "truncated"}`, oldest first, each with its saved position (zeros/false when none) (see [Uploads](#uploads)) |
| `POST /api/v1/uploads?filename=` | site | Store the request body as a new upload and return it; 422 for a file type that is not audio, or an empty body |
| `DELETE /api/v1/uploads?key=` | site | Delete an upload and its saved position (idempotent) |
| `GET /api/v1/uploads/audio?key=` | site | Audio stream proxy, as for an episode |
| `GET /api/v1/uploads/progress?key=` | site | Saved position (zeros/false when none) |
| `POST /api/v1/uploads/progress?key=` | site + session | `{position_ms, duration_ms?, completed?}`; 404 for a missing upload |

"Session" routes require `X-Player-Session`: missing → 401 `{"detail": "missing session token"}`, displaced → 409 `{"detail": "session displaced"}`.

### Audio stream proxy

`GET /api/v1/shows/episodes/{episode_id}/audio` resolves the episode id to an S3 key, forwards the client's `Range` header to S3 when present, and streams the S3 body back in 64 KiB chunks. `Content-Type` comes from the key extension (`.m4a` → `audio/mp4`, `.ogg` → `audio/ogg`; `audio_type` in `src/audio.rs`); `Accept-Ranges`, `Content-Length`, and `Content-Range` are passed through. It returns `206` only when S3 returns `Content-Range`, otherwise `200`; 404 for a missing episode or object, 416 for an unsatisfiable range, 502 for other upstream failures. If the upstream body breaks mid-stream the response is aborted and the failure logged.

### Uploads

Audio files added and deleted from the web UI and the desktop client, and played there and in the iOS app, in a bucket of their own (`UPLOADS_S3_*`) that the server reads and writes. Without one, every `/uploads` route answers 404 and no client shows its Uploads page. The types taken are `.m4a`, `.ogg` and `.mp3`, told by the file name's extension alone. What is inside is not looked at, so a client may be unable to play a file that was taken: iOS, for one, plays Opus in an `.ogg` but not Vorbis.

- **Key** — `<folder>/yyyy/mm/dd/hhmmss-<filename>`, in UTC. It is the only record of an upload: there is no sidecar, no table, and the indexer never sees the bucket. The name and the upload time are read back from the key, and an object whose key does not have that form is ignored. Clients name an upload by its key without the folder, and `Upload::parse` takes nothing but that form, so a request cannot reach other objects of the bucket. An upload whose key is taken gets the next free second.
- **Listing** — one `ListObjectsV2` request of 1,000 objects. S3 lists in ascending key order and has no other, so with more than 1,000 objects it is the newest that are missing; `truncated` says so, and the page warns.
- **Uploading** — the file is the request body, passed on to S3 in one `PutObject` as it arrives, so it is never held whole and needs a `Content-Length`. A body that ends early fails the PUT, which leaves no object. The S3 client's read timeout is off for this call, because it runs while the body is sent; an upload that makes no progress for 60s is ended instead.
- **Position** — `upload_play_state`, by key, written under the same player session as an episode's. A save looks for the file first (404 without it), and a lock per upload orders it with a delete, so a deleted upload's position does not come back. Uploads are not in the home rows.

### Database

One sqlx pool (max 5 connections). Queries are plain runtime-checked SQL mapped with `FromRow`; chapters round-trip as `JSONB` via `sqlx::types::Json`.

Schema is created at startup by `db::connect` using `IF NOT EXISTS` statements:

- **`shows`** — station/name records, unique by station and show name.
- **`episodes`** — S3 key, show, air date, optional chapters, time slot, and title, and a soft-delete flag. The indexer toggles the flag when keys disappear from or reappear in S3.
- **`player_session`** — the single currently-active player session, including its token, claim time, and last heartbeat. It is global and not scoped to an episode.
- **`episode_play_state`** — per-episode playback position, duration, last-played timestamp, and completion state.
- **`upload_play_state`** — the same for an upload, by its key in the uploads folder.
- **`favorite_shows`** — favorited show ids with the time they were favorited.

### Indexer

`indexer::run`:

1. List `shows/` with delimiter `/` to discover station prefixes.
2. For each station prefix, list every key and split the listing into the set of audio keys (`.m4a` and `.ogg`) and the list of `.metadata.json` sidecar keys.
3. For each sidecar, derive `audio_key` by stripping `.metadata.json`. Skip if the audio key is not in the listed set (sidecar without audio file).
4. Fetch the sidecar and parse it as a JSON object. `show_metadata::extract_show_metadata` reads `show.{name, title, date, start, end}` into a `ShowMetadata` (name, title, `aired_on`, `time_slot`) or a `ShowMetadataError`. Sidecars whose `show.date` is missing are skipped at INFO; sidecars without the `type` `show`, and structurally invalid ones (missing `show` object, missing/empty name, malformed date, a non-printable character in the name or title, a NUL in a chapter's title) are skipped at WARN. `time_slot` is `HHMM_HHMM` when both `show.start` and `show.end` are `HH:MM`, otherwise NULL.
5. Upsert `shows` (keyed on station + name, cached per run), then `INSERT … ON CONFLICT (s3_key) DO NOTHING` into `episodes` (`--overwrite`: `DO UPDATE` of show, date, time slot, and title).
6. For each written episode, `normalize_chapters` runs over the same sidecar's `chapters` array (`start_ms_in_show` / `end_ms_in_show` / `title`) and sets `episodes.chapters` — no second S3 fetch. An overwritten episode whose sidecar has no chapter list gets its chapters cleared.
7. Soft-delete any `episodes.s3_key` not seen in this run — skipped if any sidecar fetch failed or no station was found; restore any previously-deleted key that reappeared.

The sidecar is the only metadata source — the S3 key is treated purely as the audio path, not parsed for show name or air time. What it must hold is in [Sidecar requirements](#sidecar-requirements).

The indexer is safe to re-run: every write is an upsert or a conditional update.

#### Sidecar requirements

Any importer can feed OwnPlayer: it uploads the audio to `shows/<station>/…/<name>.m4a` (or `.ogg`) and, beside it, a JSON object at the same key plus `.metadata.json`. The station comes from the key; everything else comes from the sidecar:

| Field | Required | Without it |
|---|---|---|
| `type` | yes, `"show"` | Episode skipped (WARN), as with any other value |
| `show.name` | yes, a non-empty string | Episode skipped (WARN) |
| `show.date` | yes, `YYYY-MM-DD` | Episode skipped (INFO if missing, WARN if malformed): episodes are browsed by year and month |
| `show.title` | no, a string | Episode without a title of its own, as with a blank one: clients show only its date and time |
| `show.start`, `show.end` | no, `HH:MM` | Unless both are valid, the episode has no time slot: clients show none, and it sorts after the day's episodes that have one |
| `chapters` | no, an array | Episode without chapters (WARN) |
| `chapters[*].start_ms_in_show`, `end_ms_in_show` | yes, for each chapter | That chapter is dropped, as it is unless both are integers with 0 ≤ start < end |
| `chapters[*].title` | no, a string | Empty title |

`show.name` and `show.title` may hold only printable characters: a control character in either, such as a tab, a line break, or a NUL, skips the episode (WARN). So does a NUL in a chapter's title, which Postgres cannot store.

`type` says what kind of audio the sidecar describes. `"show"` is the only kind so far; others, such as uploaded files, may follow. It is for the indexer alone: it is not stored, and the API and the clients do not have it.

Chapter times are milliseconds from the start of the audio file, so a show whose time of day is unknown needs only its date. Other fields are ignored, wall-clock chapter times included. For example, without a time of day:

```json
{
  "type": "show",
  "show": { "name": "My Show", "title": "The first one", "date": "2026-04-05" },
  "chapters": [{ "start_ms_in_show": 0, "end_ms_in_show": 600000, "title": "Intro" }]
}
```

These are OwnPlayer's requirements alone. `radio_show_tools` is one importer, and its `docs/show_sidecar.md` says what its own transcribe and summarize steps read from the same file: `show.date` is optional there, but not here.

## Frontend

### Routing

`frontend/src/routes/router.tsx` defines the route tree under a single `RootLayout`:

```
/                              → HomePage       (Favorites + Continue listening + Recently Completed)
/stations                      → StationsPage   (station list)
/stations/:station             → ShowsPage
/shows/:show_id                → YearsPage
/shows/:show_id/:year          → MonthsPage
/shows/:show_id/:year/:month   → EpisodesPage
/favorites/:show_id            → FavoritesPage  (a favorite show's latest episodes)
/player/:episode_id            → PlayerPage
/uploads                       → UploadsPage    (upload, list with upload dates and saved positions newest first, delete)
/uploads/play?key=             → UploadPlayerPage
/status                        → StatusPage     (version, API URL, P2P endpoint ID, asked for again by a button; player session, with a check-now button; last progress save)
```

In release builds the SPA is embedded in the binary and served by `assets::static_handler`, which answers any path that is not a bundled file with `index.html`. That is how deep links survive a hard refresh.

### Secure context

`frontend/src/preflight.ts` runs before React mounts and refuses to start the SPA outside a secure context, rendering a plain-DOM message with the page's origin. The audio cache needs Cache Storage, which browsers only expose in a secure context; refusing once keeps every other module free of a fallback path. The server speaks plain HTTP, so the secure context comes from how the page is reached: loopback (`localhost`, `127.0.0.1`, `[::1]`, any `.localhost` name) or a TLS-terminating reverse proxy. A LAN address over plain `http://` is refused. The server-rendered `/login` form is not part of the SPA and still loads.

### Data layer

- **`frontend/src/lib/api.ts`** — `apiFetch` (GET), `apiPostJson` (POST), and `apiDelete` (DELETE) wrap `fetch` and on 401 redirect to `/login?next=…`. `playerApi` is a small typed object exposing `claim`, `validate`, `progress` (carries `completed`), `getProgress`, `deleteProgress`; progress is addressed by API path, an episode's or an upload's. `uploadsApi` is `list`, `upload` (an `XMLHttpRequest`, for its upload progress) and `remove`.
- **`components/audio-player.tsx`** — `AudioPlayer`, the player of both the episode and the upload page. It is given an `AudioSource`: where the audio and its position are, what to show, and the chapters, if any.
- **`lib/audio-cache.ts`** — single-file audio cache in Cache Storage (`ownplayer-audio`), matching the Apple app, for episodes and uploads alike: opening a player page plays the local copy if this episode is cached, else streams. Once the tab's player session is active, every other episode's file is dropped and the whole file downloads alongside the stream; the player swaps to the local copy at the same position the next time it is paused. A tab that starts playback with the local copy already loaded drops any other episode cached since, but does not put its own copy back if another tab replaced it: it keeps playing from memory, and the next visit downloads again. A local copy the browser cannot load is dropped and the page streams for the rest of the visit, resuming playback if it was playing.
- **`useMediaSession(options)`** (`lib/use-media-session.ts`) — publishes the player to the OS media controls (lock screen, notification, headsets, cars) through the Media Session API: title, artwork (`public/artwork/*.png`), playback state, position for the scrubber, and handlers for play, pause, seek and scrub. Next/previous skip 30s forward and 15s back, since headsets often have only those buttons. Everything is cleared when the page closes and while it may not play (not the active session, awaiting a replay confirmation, unplayable audio); in the latter case a play handler that does nothing stays, because without one the browser starts the audio itself on a media key. Known limitation: while the stream loads to replace an unreadable local copy mid-playback, the player shows as paused although it will resume, so a headset's play/pause button needs two presses to cancel the resume.
- **`useFetch<T>(path)`** (`lib/use-fetch.ts`) — drop-in `{ data, error, loading }` hook used by every list page.
- **`usePlayerSession(episodeId)`** (`lib/playerSession.ts`) — owns the player session lifecycle:
  - On a fresh tab, starts inactive so opening a player page does not displace another device. The user must explicitly start playback, which calls `claim()`.
  - The claim token is stored in a ref AND mirrored to `sessionStorage` (key `ownplayer.session_token`) so the same tab rehydrates as `active` across React remounts, hot reloads, full reloads, and navigation between episodes — no per-episode scoping, since the backend session row is global.
  - Token is sent as `X-Player-Session` on every write.
  - State machine: `inactive → pending → active | displaced | error`. Transient call failures (network, 5xx) keep the active session and surface a non-blocking `transientError`; only HTTP 409 flips to `displaced`.
  - A periodic heartbeat calls `validate` while paused.
  - Exposes `postProgress` (which carries the `completed` flag) and `claim`.
  - Keeps `lastProgressSavedAt`, when the server last accepted a progress write from this tab (mirrored to `sessionStorage`, key `ownplayer.last_progress_saved_at`), for the status page. The Stations page's "Mark as completed" writes progress itself and records it with `noteProgressSaved`.

### Build / dev

`frontend/vite.config.ts` proxies `/api` and `/login` to the backend dev server so Vite and the Rust server work as one origin from the browser's perspective. Dev builds of the binary embed no UI. Release builds run `bun run build` from `build.rs` into Cargo's `OUT_DIR` (`OWNPLAYER_FRONTEND_OUT_DIR`), compile it in with `rust-embed`, and need no proxy.

## Key flows

### Indexing

```
ownplayer index
  → sqlx pool + bootstrap_schema
  → S3 ListObjectsV2 (paginated) per station prefix
  → split listing into audio set (.m4a, .ogg) and .metadata.json sidecars
  → for each sidecar with a matching audio file:
       GetObject sidecar (once)
       → extract_show_metadata (show.name/title/date/start/end)
       → shows upsert  ──→ episodes insert
       → normalize_chapters over the same dict → chapters JSONB
  → soft-delete missing keys; restore reappeared keys
```

### Playback (one tab)

```
PlayerPage mounts
  → GET  /api/v1/player/episodes/{id}/progress   (seeks audio to saved pos)
  → user clicks "Take over playback":
       POST /api/v1/player/session/claim    (gets session_token)
  → audio plays, periodically and on pause:
       POST /api/v1/player/episodes/{id}/progress  with X-Player-Session
  → on `ended`:
       POST /api/v1/player/episodes/{id}/progress  with completed=true (sets completed=TRUE)
```

### Single active session (displacement)

`player_session` has exactly one row. Claiming a session is the operation that makes a player active and displaces any previous token, so the frontend only calls it from the explicit takeover control. Every other mutating player API validates the presented token against that row before doing player-state work. If validation matches no row, the token has been displaced by another claim and the route raises HTTP 409. The frontend hook flips state to `displaced` and disables playback controls until the user explicitly takes over again. While paused, the validate ping lets a displaced tab notice without waiting for the next progress write.

### Home rows

The home page (`/`) is what was listened to, as horizontal rails. The stations are on a page of their own, `/stations`, which the header links to.

- **Favorites** — `GET /api/v1/shows/favorites` returns the shows marked as favorites.
- **Continue listening** — `GET /api/v1/player/in-progress` returns incomplete episodes with enough saved duration and remaining playback time to resume.
- **Recently Completed** — `GET /api/v1/player/recent-completed` returns completed episodes ordered by last playback.

The two episode filters are mutually exclusive, so an episode should not appear in both. A rail with nothing in it is not shown; with all three empty the page says so and links to the stations.

## Tests

`cargo test` runs unit tests beside the code; they need no services:

- Pure functions: sidecar parsing and chapter normalization (`show_metadata.rs`), summary prefix and chapter-file parsing (`summaries.rs`), month ranges (`shows.rs`), token/`next` helpers (`auth.rs`), `positive_id`/`limit_param` (`server.rs`), error rendering (`error.rs`), CLI parsing (`cli.rs`), `DATABASE_URL` vs `POSTGRES_*` resolution (`db.rs`).
- S3 logic against `aws-smithy-mocks` clients: listing pagination and fetches (`s3.rs`), station discovery and sidecar decoding (`indexer.rs`), the audio proxy's 200/206 headers and S3-error → 404/416/502 mapping plus presigning (`audio.rs`), summaries (`summaries.rs`), uploads (`uploads.rs`).
- Router tests through `tower::ServiceExt::oneshot` with a lazy, never-connecting pool (`test_support.rs`): login form and cookie flow, bearer/cookie auth, 401/redirect behaviour, validation 422s, missing session tokens.
- P2P in process (`p2p.rs`): a server endpoint and the app's bridge on loopback, with relays off and the same lazy pool. Sign-in and the auth gate work through the bridge as they do over HTTP, and a server that is gone shows as a transport error and an `Unreachable` state. One of these waits out the 15s dial timeout.

`tests/e2e.rs` is the end-to-end suite: it runs the real `ownplayer` binary (`index` and `server`) against a [Silo](https://github.com/pgsty/silo) S3 server (a MinIO fork) and Postgres, seeding objects with the S3 SDK and asserting over HTTP and SQL. It covers the indexer (skips, overwrite, soft-delete/restore, via its `done:` stats line), every API route, auth flows, audio ranges and presigned URLs, chapter summaries, uploads, the player session, `POSTGRES_*` settings, SIGTERM shutdown, and P2P: the app's bridge against the real binary, by address so no relay is involved, for sign-in, browsing, audio and progress writes. Each test makes its own bucket and database, so tests run in parallel. The tests are `#[ignore]`d; `scripts/e2e.sh` downloads Silo (checksum-pinned, into `tmp/tools`), starts it and a `postgres:17-alpine` container (podman or docker, or an existing server via `OWNPLAYER_E2E_DATABASE_URL`), runs them, and tears everything down. `scripts/e2e.sh --coverage` runs unit and e2e tests under `cargo-llvm-cov` for one combined report (`tmp/coverage/`).

## Deployment

The Dockerfile compiles nothing: its one stage, `runtime-prebuilt`, copies the Linux binary built by the release workflow (frontend embedded) into a `debian:trixie-slim` runtime with `tini`. `ENTRYPOINT` is `tini --` and `CMD` is `ownplayer server`, with `SERVER_HOST=0.0.0.0`.

CI (`.github/workflows/ci.yml`, started by hand) runs clippy, unit tests, a CLI smoke test, the e2e suite (`scripts/e2e.sh` with a Postgres service container), and the frontend lint/typecheck/build. A separate job lints and tests the desktop client on Linux and Windows; on macOS that is a workflow of its own (`desktop-macos.yml`), also started by hand, which runs on the organization's self-hosted `macvm` runners (they take only workflows as they are on `main`). The release workflow (`release.yml`) builds the frontend once, embeds it into the Linux and macOS server binaries via `OWNPLAYER_PREBUILT_FRONTEND`, builds the Apple app's P2P core with `build-apple.sh`, packages the desktop client (a signed and notarized `.dmg`, an `.msi`, and a `.deb` per Debian/Ubuntu release and architecture), publishes a GitHub release, and pushes multi-arch images. There is no automated indexer run; `ownplayer index` is invoked manually or by an out-of-band scheduler when new files land in S3.

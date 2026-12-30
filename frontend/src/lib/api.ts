// The one API version the server serves. Every other `/api/*` path answers
// 400, so this moves in step with `API_PREFIX` in src/server.rs.
const API_BASE = '/api/v1'

/** The URL of an API path such as `/shows/stations`. */
export function apiUrl(path: string): string {
  return `${API_BASE}${path}`
}

export class ApiError extends Error {
  status: number
  constructor(status: number, message: string) {
    super(message)
    this.status = status
    this.name = 'ApiError'
  }
}

/** The `detail` of an error body, else the body itself, else the status. */
function errorDetail(status: number, raw: string): string {
  if (!raw) return `HTTP ${status}`
  try {
    const body = JSON.parse(raw) as { detail?: unknown }
    if (typeof body.detail === 'string') return body.detail
  } catch {}
  return raw
}

async function readErrorDetail(response: Response): Promise<string> {
  return errorDetail(response.status, await response.text())
}

function redirectToLogin(): never {
  const next = window.location.pathname + window.location.search
  window.location.assign(`/login?next=${encodeURIComponent(next)}`)
  // Block the caller forever — the page is unloading.
  throw new ApiError(401, 'unauthenticated')
}

export async function apiFetch<T>(path: string): Promise<T> {
  const response = await fetch(apiUrl(path))
  if (response.status === 401) redirectToLogin()
  if (!response.ok) {
    throw new ApiError(response.status, await readErrorDetail(response))
  }
  return (await response.json()) as T
}

export async function apiPostJson<T>(
  path: string,
  body: unknown,
  headers?: Record<string, string>,
): Promise<T> {
  const response = await fetch(apiUrl(path), {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...(headers ?? {}) },
    body: JSON.stringify(body),
  })
  if (response.status === 401) redirectToLogin()
  if (!response.ok) {
    throw new ApiError(response.status, await readErrorDetail(response))
  }
  return (await response.json()) as T
}

export async function apiDelete<T>(
  path: string,
  headers?: Record<string, string>,
): Promise<T> {
  const response = await fetch(apiUrl(path), {
    method: 'DELETE',
    headers: headers ?? {},
  })
  if (response.status === 401) redirectToLogin()
  if (!response.ok) {
    throw new ApiError(response.status, await readErrorDetail(response))
  }
  return (await response.json()) as T
}

export interface Station {
  id: string
  show_count: number
}
export interface StationsResponse {
  stations: Station[]
}

export interface Show {
  id: number
  name: string
  episode_count: number
  is_favorite: boolean
}
export interface ShowsResponse {
  shows: Show[]
}

export interface FavoriteShow {
  id: number
  station: string
  name: string
  episode_count: number
  favorited_at: string
  latest_aired_on: string | null
}
export interface FavoritesResponse {
  favorites: FavoriteShow[]
}

export interface ShowEpisode {
  id: number
  aired_on: string
  time_slot: string | null
  title: string | null
  show_id: number
  show_name: string
  station: string
  position_ms: number
  duration_ms: number | null
  completed: boolean
  last_played_at: string | null
}
export interface RecentShowEpisodesResponse {
  show: ShowDetail
  episodes: ShowEpisode[]
}

export interface ShowDetail {
  id: number
  station: string
  name: string
  episode_count: number
}

export interface MonthBucket {
  year: number
  month: number
  episode_count: number
}
export interface MonthsResponse {
  show: ShowDetail
  months: MonthBucket[]
}

export interface Chapter {
  title: string
  start: number
  end: number
}

export interface Episode {
  id: number
  aired_on: string
  time_slot: string | null
  title: string | null
  s3_key: string
  chapters: Chapter[] | null
}
export interface EpisodesResponse {
  show: ShowDetail
  episodes: Episode[]
}

export interface EpisodeDetail extends Episode {
  show: ShowDetail
}

export interface ChapterSummary {
  // Parsed from the source filename `chapter_NN.md` — 1-based under the
  // canonical naming (the first chapter is `chapter_01.md`).
  index: number
  content: string
}
export interface ChapterSummariesResponse {
  summaries: ChapterSummary[]
}

export interface ProgressResponse {
  position_ms: number
  duration_ms: number | null
  completed: boolean
  last_played_at?: string | null
}

export interface RecentEpisode {
  id: number
  aired_on: string
  time_slot: string | null
  title: string | null
  show_id: number
  show_name: string
  station: string
  position_ms: number
  duration_ms: number | null
  last_played_at: string
}

export interface RecentResponse {
  episodes: RecentEpisode[]
}

export interface ClaimResponse {
  session_token: string
}

export interface StatusResponse {
  version: string
  /** The server's iroh endpoint ID, or null when it does not serve P2P. */
  p2p_endpoint_id: string | null
  /** Whether the server has a bucket for uploads. */
  uploads_enabled: boolean
}

export interface Upload {
  /** Names the upload in every request about it. */
  key: string
  filename: string
  uploaded_at: string
}
/** With its saved position: zero and not completed when never played. */
export interface ListedUpload extends Upload, ProgressResponse {}
export interface UploadsResponse {
  /** Oldest first. */
  uploads: ListedUpload[]
  /** There are more than these; those left out are the newest. */
  truncated: boolean
}

export function episodeAudioPath(id: number): string {
  return `/shows/episodes/${id}/audio`
}

export function episodeProgressPath(id: number): string {
  return `/player/episodes/${id}/progress`
}

export function uploadAudioPath(key: string): string {
  return `/uploads/audio?key=${encodeURIComponent(key)}`
}

export function uploadProgressPath(key: string): string {
  return `/uploads/progress?key=${encodeURIComponent(key)}`
}

export const showsApi = {
  listFavorites: () => apiFetch<FavoritesResponse>('/shows/favorites'),
  addFavorite: (id: number) =>
    apiPostJson<{ status: string }>(`/shows/${id}/favorite`, {}),
  removeFavorite: (id: number) =>
    apiDelete<{ status: string }>(`/shows/${id}/favorite`),
  recentEpisodes: (id: number, limit = 20) =>
    apiFetch<RecentShowEpisodesResponse>(
      `/shows/${id}/recent-episodes?limit=${limit}`,
    ),
}

export const playerApi = {
  claim: () => apiPostJson<ClaimResponse>('/player/session/claim', {}),
  validate: (sessionToken: string) =>
    apiPostJson<{ status: string }>(
      '/player/session/validate',
      {},
      { 'X-Player-Session': sessionToken },
    ),
  /** `progressPath` is an episode's or an upload's. */
  progress: (
    progressPath: string,
    sessionToken: string,
    positionMs: number,
    durationMs: number | null,
    completed: boolean,
  ) =>
    apiPostJson<{ status: string }>(
      progressPath,
      {
        position_ms: positionMs,
        ...(durationMs != null ? { duration_ms: durationMs } : {}),
        completed,
      },
      { 'X-Player-Session': sessionToken },
    ),
  getProgress: (progressPath: string) =>
    apiFetch<ProgressResponse>(progressPath),
  deleteProgress: (episodeId: number, sessionToken: string) =>
    apiDelete<{ status: string }>(episodeProgressPath(episodeId), {
      'X-Player-Session': sessionToken,
    }),
}

/**
 * Send one file, with `fetch`'s errors. An XMLHttpRequest, because `fetch`
 * does not say how much of a request body has been sent.
 */
function uploadFile(
  file: File,
  signal: AbortSignal,
  onProgress: (fraction: number) => void,
): Promise<Upload> {
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest()
    xhr.open(
      'POST',
      apiUrl(`/uploads?filename=${encodeURIComponent(file.name)}`),
    )
    xhr.upload.onprogress = (e) => {
      if (e.lengthComputable && e.total > 0) onProgress(e.loaded / e.total)
    }
    xhr.onload = () => {
      try {
        if (xhr.status === 401) redirectToLogin()
        if (xhr.status < 200 || xhr.status >= 300) {
          throw new ApiError(
            xhr.status,
            errorDetail(xhr.status, xhr.responseText),
          )
        }
        resolve(JSON.parse(xhr.responseText) as Upload)
      } catch (e) {
        reject(e)
      }
    }
    xhr.onerror = () => reject(new Error('the connection failed'))
    xhr.onabort = () => reject(new DOMException('aborted', 'AbortError'))
    signal.addEventListener('abort', () => xhr.abort(), { once: true })
    xhr.send(file)
  })
}

export const uploadsApi = {
  list: () => apiFetch<UploadsResponse>('/uploads'),
  upload: uploadFile,
  remove: (key: string) =>
    apiDelete<{ status: string }>(`/uploads?key=${encodeURIComponent(key)}`),
}

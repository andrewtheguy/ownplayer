// Single-file audio cache, the web counterpart of the Apple app's
// AudioDownloader: the episode or upload being played is downloaded whole into
// Cache Storage, every other file is dropped, and the copy survives reloads and
// browser restarts. Cache Storage only exists in a secure context, which
// preflight.ts requires before the app starts.

import { apiUrl } from '@/lib/api'

const CACHE_NAME = 'ownplayer-audio'

/** A file is cached under the API path it comes from. */
function cacheKey(audioPath: string): string {
  return `/audio-cache/${encodeURIComponent(audioPath)}`
}

/** The cached copy of a file, or null when there is none. */
export async function getCachedAudio(audioPath: string): Promise<Blob | null> {
  const cache = await caches.open(CACHE_NAME)
  const response = await cache.match(cacheKey(audioPath))
  if (!response) return null
  const blob = await response.blob()
  if (blob.size > 0) return blob
  await cache.delete(cacheKey(audioPath))
  return null
}

/** Drop a file's cached copy, e.g. one the browser cannot decode. */
export async function deleteCachedAudio(audioPath: string): Promise<void> {
  const cache = await caches.open(CACHE_NAME)
  await cache.delete(cacheKey(audioPath))
}

/** Drop every cached file except this one. */
export async function purgeAudioCacheExcept(audioPath: string): Promise<void> {
  const cache = await caches.open(CACHE_NAME)
  const keep = cacheKey(audioPath)
  const requests = await cache.keys()
  await Promise.all(
    requests
      .filter((request) => new URL(request.url).pathname !== keep)
      .map((request) => cache.delete(request)),
  )
}

/**
 * Download a whole file into the cache and return it. The entry is
 * written only once the body has been read to the end, so an aborted or broken
 * download leaves nothing behind.
 */
export async function downloadAudio(
  audioPath: string,
  signal: AbortSignal,
  onProgress: (fraction: number) => void,
): Promise<Blob> {
  const response = await fetch(apiUrl(audioPath), { signal })
  if (response.status !== 200 || !response.body) {
    throw new Error(`audio download failed: HTTP ${response.status}`)
  }
  const total = Number(response.headers.get('Content-Length')) || 0
  const [toCache, toCount] = response.body.tee()
  const cache = await caches.open(CACHE_NAME)
  const stored = cache.put(
    cacheKey(audioPath),
    new Response(toCache, {
      headers: {
        'Content-Type': response.headers.get('Content-Type') ?? 'audio/mpeg',
      },
    }),
  )
  // Awaited below; this only keeps an abort mid-read from surfacing as an
  // unhandled rejection.
  stored.catch(() => {})

  const reader = toCount.getReader()
  let loaded = 0
  for (;;) {
    const { done, value } = await reader.read()
    if (done) break
    loaded += value.byteLength
    if (total > 0) onProgress(Math.min(loaded / total, 1))
  }
  await stored
  if (total > 0 && loaded !== total) {
    await cache.delete(cacheKey(audioPath))
    throw new Error(`audio download truncated: ${loaded} of ${total} bytes`)
  }

  const blob = await getCachedAudio(audioPath)
  if (!blob) throw new Error('audio download produced an empty file')
  return blob
}

import {
  createContext,
  type ReactNode,
  useCallback,
  useContext,
  useEffect,
  useRef,
  useState,
} from 'react'
import { ApiError, playerApi } from '@/lib/api'

// Global per tab — the backend session row is single-row, not scoped per episode.
const STORAGE_KEY = 'ownplayer.session_token'

export function readStoredToken(): string | null {
  try {
    const v = sessionStorage.getItem(STORAGE_KEY)
    return v && v.length > 0 ? v : null
  } catch {
    return null
  }
}

function writeStoredToken(token: string): void {
  try {
    sessionStorage.setItem(STORAGE_KEY, token)
  } catch {}
}

function clearStoredToken(): void {
  try {
    sessionStorage.removeItem(STORAGE_KEY)
  } catch {}
}

// When the server last accepted a progress write from this tab, for the
// status page. Kept with the token, so a reload does not forget it.
const LAST_PROGRESS_SAVED_KEY = 'ownplayer.last_progress_saved_at'

function readLastProgressSavedAt(): number | null {
  try {
    const at = Number(sessionStorage.getItem(LAST_PROGRESS_SAVED_KEY))
    return at > 0 ? at : null
  } catch {
    return null
  }
}

function writeLastProgressSavedAt(at: number): void {
  try {
    sessionStorage.setItem(LAST_PROGRESS_SAVED_KEY, String(at))
  } catch {}
}

export type PlayerSessionStatus =
  | 'inactive'
  | 'pending'
  | 'active'
  | 'displaced'
  | 'error'

export const PLAYER_SESSION_STATUS_LABEL: Record<PlayerSessionStatus, string> =
  {
    active: 'Active',
    pending: 'Pending',
    inactive: 'Inactive',
    displaced: 'Displaced',
    error: 'Error',
  }

export type SessionWriteResult =
  | 'ok'
  | 'inactive'
  | 'displaced'
  | 'transient'
  | 'error'

export interface PlayerSessionContextValue {
  status: PlayerSessionStatus
  error: string | null
  transientError: string | null
  /** Epoch milliseconds of the last progress write the server accepted. */
  lastProgressSavedAt: number | null
  /**
   * Record that the server accepted a progress write just now. `token` is
   * the session token the write carried: if the tab still holds it, this
   * also clears `transientError`. `postProgress` does it itself; this is for
   * a write made without it.
   */
  noteProgressSaved: (token: string) => void
  claim: () => Promise<SessionWriteResult>
  validate: () => Promise<SessionWriteResult>
  postProgress: (
    progressPath: string,
    positionMs: number,
    durationMs: number | null,
    completed: boolean,
  ) => Promise<SessionWriteResult>
}

const HEARTBEAT_MS = 30_000

const PlayerSessionContext = createContext<PlayerSessionContextValue | null>(
  null,
)

export function PlayerSessionProvider({ children }: { children: ReactNode }) {
  const [initialToken] = useState<string | null>(readStoredToken)
  const tokenRef = useRef<string | null>(initialToken)
  const [status, setStatus] = useState<PlayerSessionStatus>(
    initialToken ? 'active' : 'inactive',
  )
  const [error, setError] = useState<string | null>(null)
  const [transientError, setTransientError] = useState<string | null>(null)
  const [lastProgressSavedAt, setLastProgressSavedAt] = useState<number | null>(
    readLastProgressSavedAt,
  )

  // Re-entry guard: a duplicate call (double-tap, assistive tech) within the
  // render-commit window where the takeover button is still clickable returns
  // the same in-flight promise instead of issuing a second POST whose response
  // could land out of order and leave us holding a token the server already
  // displaced.
  const inflightClaimRef = useRef<Promise<SessionWriteResult> | null>(null)
  const claim = useCallback((): Promise<SessionWriteResult> => {
    if (inflightClaimRef.current) return inflightClaimRef.current
    setStatus('pending')
    const p = (async (): Promise<SessionWriteResult> => {
      try {
        const res = await playerApi.claim()
        tokenRef.current = res.session_token
        writeStoredToken(res.session_token)
        setStatus('active')
        setError(null)
        setTransientError(null)
        return 'ok'
      } catch (e) {
        tokenRef.current = null
        clearStoredToken()
        setStatus('error')
        setError(e instanceof Error ? e.message : String(e))
        return 'error'
      } finally {
        inflightClaimRef.current = null
      }
    })()
    inflightClaimRef.current = p
    return p
  }, [])

  // 409 is the only authoritative "session gone" signal; everything else is transient.
  // `token` is the one the failed request carried. Two requests can be out at
  // once (the heartbeat, a progress write, a check from the status page), and
  // the later answer may arrive after a takeover: it is about a token this tab
  // no longer holds, so it changes nothing here.
  const handleSessionError = useCallback(
    (e: unknown, token: string): 'displaced' | 'transient' => {
      const gone = e instanceof ApiError && e.status === 409
      if (tokenRef.current !== token) return gone ? 'displaced' : 'transient'
      if (gone) {
        tokenRef.current = null
        clearStoredToken()
        setStatus('displaced')
        setError(null)
        setTransientError(null)
        return 'displaced'
      }
      setTransientError(e instanceof Error ? e.message : String(e))
      return 'transient'
    },
    [],
  )

  const noteProgressSaved = useCallback((token: string) => {
    // The time is the tab's, whichever session the write was made under.
    const now = Date.now()
    writeLastProgressSavedAt(now)
    setLastProgressSavedAt(now)
    // A write got through, so an earlier failure is no longer the latest
    // news. Not when it was made under a token since replaced: the error is
    // then the new session's.
    if (tokenRef.current === token) setTransientError(null)
  }, [])

  const validate = useCallback(async (): Promise<SessionWriteResult> => {
    const token = tokenRef.current
    if (!token) return 'inactive'
    try {
      await playerApi.validate(token)
      if (tokenRef.current === token) setTransientError(null)
      return 'ok'
    } catch (e) {
      return handleSessionError(e, token)
    }
  }, [handleSessionError])

  const postProgress = useCallback(
    async (
      progressPath: string,
      positionMs: number,
      durationMs: number | null,
      completed: boolean,
    ): Promise<SessionWriteResult> => {
      const token = tokenRef.current
      if (!token) return 'inactive'
      try {
        await playerApi.progress(
          progressPath,
          token,
          positionMs,
          durationMs,
          completed,
        )
        noteProgressSaved(token)
        return 'ok'
      } catch (e) {
        return handleSessionError(e, token)
      }
    },
    [handleSessionError, noteProgressSaved],
  )

  // Verify a rehydrated token once on mount so a stale one flips to 'displaced'
  // immediately instead of waiting for the first heartbeat. initialToken is
  // captured at mount via lazy useState, so it's stable across renders.
  useEffect(() => {
    if (initialToken) void validate()
  }, [initialToken, validate])

  // Periodic heartbeat on every screen while we hold a session. Skip ticks while
  // the tab is hidden, and re-validate immediately on hidden→visible to catch
  // displacement that happened in the background.
  useEffect(() => {
    if (status !== 'active') return
    const tick = () => {
      if (!document.hidden) void validate()
    }
    const id = window.setInterval(tick, HEARTBEAT_MS)
    const onVisibility = () => {
      if (!document.hidden) void validate()
    }
    document.addEventListener('visibilitychange', onVisibility)
    return () => {
      window.clearInterval(id)
      document.removeEventListener('visibilitychange', onVisibility)
    }
  }, [status, validate])

  const value: PlayerSessionContextValue = {
    status,
    error,
    transientError,
    lastProgressSavedAt,
    noteProgressSaved,
    claim,
    validate,
    postProgress,
  }

  return (
    <PlayerSessionContext.Provider value={value}>
      {children}
    </PlayerSessionContext.Provider>
  )
}

export function usePlayerSession(): PlayerSessionContextValue {
  const ctx = useContext(PlayerSessionContext)
  if (ctx === null) {
    throw new Error(
      'usePlayerSession must be used within PlayerSessionProvider',
    )
  }
  return ctx
}

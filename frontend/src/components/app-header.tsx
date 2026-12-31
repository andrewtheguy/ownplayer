import { useCallback, useEffect, useRef } from 'react'
import { Link } from 'react-router-dom'
import type { StatusResponse } from '@/lib/api'
import {
  PLAYER_SESSION_STATUS_LABEL,
  type PlayerSessionStatus,
  usePlayerSession,
} from '@/lib/playerSession'
import { useFetch } from '@/lib/use-fetch'

const STATUS_DOT: Record<PlayerSessionStatus, string> = {
  active: 'bg-green-500',
  pending: 'bg-muted-foreground',
  inactive: 'bg-muted-foreground',
  displaced: 'bg-amber-500',
  error: 'bg-destructive',
}

export function AppHeader() {
  const { status, claim } = usePlayerSession()
  const { data: server } = useFetch<StatusResponse>('/status')

  // Keep the last non-pending status so the label stays stable across
  // an in-flight claim() instead of flickering.
  const lastStableStatusRef = useRef<PlayerSessionStatus>(status)
  useEffect(() => {
    if (status !== 'pending') lastStableStatusRef.current = status
  }, [status])
  const displayStatus =
    status === 'pending' ? lastStableStatusRef.current : status
  const isTakingOver = status === 'pending'
  const showTakeOver = displayStatus !== 'active'

  const handleTakeOver = useCallback(async () => {
    const result = await claim()
    if (result !== 'ok') {
      console.error('Take over session failed', { result })
    }
  }, [claim])

  return (
    <header className="sticky top-0 z-10 border-b bg-background/80 backdrop-blur">
      {/* A phone has no room for one row: the links go under it. */}
      <div className="container mx-auto flex flex-wrap items-center justify-between gap-x-3 gap-y-2 px-6 py-3">
        <Link
          to="/"
          className="flex items-center gap-2 text-lg font-semibold tracking-tight"
        >
          <img
            src="/favicon.svg"
            alt=""
            aria-hidden="true"
            className="h-6 w-6 rounded-sm"
          />
          OwnPlayer
        </Link>
        <nav
          aria-label="Main"
          className="order-last flex w-full items-center gap-3 sm:order-none sm:ml-auto sm:w-auto"
        >
          <Link
            to="/stations"
            className="text-sm text-muted-foreground hover:text-foreground"
          >
            Stations
          </Link>
          {server?.uploads_enabled && (
            <Link
              to="/uploads"
              className="text-sm text-muted-foreground hover:text-foreground"
            >
              Uploads
            </Link>
          )}
          <Link
            to="/status"
            className="text-sm text-muted-foreground hover:text-foreground"
          >
            Status
          </Link>
        </nav>
        <div className="flex items-center gap-3">
          <span className="flex items-center gap-2 text-sm text-muted-foreground">
            <span
              aria-hidden="true"
              className={`h-2 w-2 rounded-full ${STATUS_DOT[displayStatus]}`}
            />
            {PLAYER_SESSION_STATUS_LABEL[displayStatus]}
          </span>
          {showTakeOver && (
            <button
              type="button"
              disabled={isTakingOver}
              onClick={() => {
                void handleTakeOver()
              }}
              className="rounded-md bg-primary px-3 py-1.5 text-sm font-medium text-primary-foreground hover:bg-primary/90 disabled:cursor-not-allowed disabled:opacity-60"
            >
              {isTakingOver ? 'Taking over…' : 'Take over'}
            </button>
          )}
        </div>
      </div>
    </header>
  )
}

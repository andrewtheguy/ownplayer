import { Check, Copy, RefreshCw } from 'lucide-react'
import { type ReactNode, useCallback, useEffect, useRef, useState } from 'react'
import { Button } from '@/components/ui/button'
import { apiFetch, apiUrl, type StatusResponse } from '@/lib/api'
import {
  PLAYER_SESSION_STATUS_LABEL,
  usePlayerSession,
} from '@/lib/playerSession'
import { useDocumentTitle } from '@/lib/use-document-title'
import { cn } from '@/lib/utils'

/**
 * What the server says of itself, asked for when the page opens and again by
 * `reload`, which keeps the last answer on screen until the next one is in.
 */
function useServerStatus() {
  const [state, setState] = useState<{
    data: StatusResponse | null
    error: string | null
    loading: boolean
  }>({ data: null, error: null, loading: true })
  // Numbers the requests, so only the latest one's answer is shown.
  const latest = useRef(0)

  const reload = useCallback(() => {
    latest.current += 1
    const request = latest.current
    setState((prev) => ({ ...prev, loading: true }))
    apiFetch<StatusResponse>('/status')
      .then((data) => {
        if (latest.current !== request) return
        setState({ data, error: null, loading: false })
      })
      .catch((e: unknown) => {
        if (latest.current !== request) return
        const error = e instanceof Error ? e.message : String(e)
        setState({ data: null, error, loading: false })
      })
  }, [])

  useEffect(() => {
    reload()
    return () => {
      latest.current += 1
    }
  }, [reload])

  return { ...state, reload }
}

/** A small button that asks for one part of the page again. */
function RefreshButton({
  label,
  busy,
  onClick,
}: {
  label: string
  busy: boolean
  onClick: () => void
}) {
  return (
    <Button
      type="button"
      variant="ghost"
      size="icon-xs"
      aria-label={label}
      title={label}
      disabled={busy}
      onClick={onClick}
    >
      <RefreshCw className={cn(busy && 'animate-spin')} />
    </Button>
  )
}

function Section({
  title,
  action,
  children,
}: {
  title: string
  action?: ReactNode
  children: ReactNode
}) {
  return (
    <section className="mb-6">
      <div className="mb-2 flex h-6 items-center gap-2">
        <h2 className="text-sm font-medium">{title}</h2>
        {action}
      </div>
      <dl className="divide-y rounded-lg border">{children}</dl>
    </section>
  )
}

function CopyButton({ text, label }: { text: string; label: string }) {
  const [copied, setCopied] = useState(false)
  // Only a secure context has a clipboard; the text stays selectable.
  if (!navigator.clipboard) return null
  return (
    <Button
      type="button"
      variant="ghost"
      size="icon-xs"
      aria-label={label}
      title={label}
      onClick={() => {
        void navigator.clipboard.writeText(text).then(() => {
          setCopied(true)
          window.setTimeout(() => setCopied(false), 1500)
        })
      }}
    >
      {copied ? <Check /> : <Copy />}
    </Button>
  )
}

function Row({
  label,
  note,
  children,
}: {
  label: string
  note?: ReactNode
  children: ReactNode
}) {
  return (
    <div className="grid gap-1 px-4 py-3 sm:grid-cols-[12rem_1fr] sm:gap-4">
      <dt className="text-sm text-muted-foreground">{label}</dt>
      <dd className="min-w-0 text-sm">
        {children}
        {note && <p className="mt-1 text-xs text-muted-foreground">{note}</p>}
      </dd>
    </div>
  )
}

function Copyable({ text, label }: { text: string; label: string }) {
  return (
    <span className="flex items-start gap-2">
      <span className="min-w-0 break-all font-mono">{text}</span>
      <CopyButton text={text} label={label} />
    </span>
  )
}

export function StatusPage() {
  useDocumentTitle('Status')
  const { data, error, loading, reload } = useServerStatus()
  const {
    status: sessionStatus,
    transientError,
    lastProgressSavedAt,
    validate,
  } = usePlayerSession()
  const [checkingSession, setCheckingSession] = useState(false)
  const origin = window.location.origin
  // Shown until the server has answered, or instead of its answer.
  const pending = error ? `Unavailable: ${error}` : 'Loading…'

  const checkSession = () => {
    setCheckingSession(true)
    void validate().finally(() => setCheckingSession(false))
  }

  return (
    <>
      <h1 className="mb-6 text-2xl font-semibold tracking-tight">Status</h1>
      <Section
        title="Server"
        action={
          <RefreshButton
            label="Ask the server again"
            busy={loading}
            onClick={reload}
          />
        }
      >
        <Row label="Version">{data ? data.version : pending}</Row>
        <Row
          label="API URL"
          note={`The app's API URL sign-in takes this address. Requests go to ${origin}${apiUrl('')}.`}
        >
          <Copyable text={origin} label="Copy the API URL" />
        </Row>
        <Row
          label="P2P endpoint ID"
          note={
            data?.p2p_endpoint_id
              ? "The app's P2P sign-in takes this ID."
              : undefined
          }
        >
          {data ? (
            data.p2p_endpoint_id ? (
              <Copyable
                text={data.p2p_endpoint_id}
                label="Copy the endpoint ID"
              />
            ) : (
              'Not enabled'
            )
          ) : (
            pending
          )}
        </Row>
      </Section>
      <Section title="This tab">
        <Row
          label="Player session"
          note={
            sessionStatus === 'active'
              ? 'Checked with the server every 30 seconds while the tab is in view.'
              : undefined
          }
        >
          <span className="flex items-center gap-2">
            {PLAYER_SESSION_STATUS_LABEL[sessionStatus]}
            {/* Only a session this tab holds can be asked about. */}
            {sessionStatus === 'active' && (
              <RefreshButton
                label="Check the session with the server now"
                busy={checkingSession}
                onClick={checkSession}
              />
            )}
          </span>
        </Row>
        <Row
          label="Last progress saved"
          note={
            transientError
              ? `The latest request failed: ${transientError}`
              : 'When the server last accepted a playback position from this tab.'
          }
        >
          {lastProgressSavedAt != null
            ? new Date(lastProgressSavedAt).toLocaleString()
            : 'Not in this tab yet'}
        </Row>
      </Section>
    </>
  )
}

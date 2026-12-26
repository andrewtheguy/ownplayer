import { Check, Copy } from 'lucide-react'
import { type ReactNode, useState } from 'react'
import { Button } from '@/components/ui/button'
import { apiUrl, type StatusResponse } from '@/lib/api'
import {
  PLAYER_SESSION_STATUS_LABEL,
  usePlayerSession,
} from '@/lib/playerSession'
import { useDocumentTitle } from '@/lib/use-document-title'
import { useFetch } from '@/lib/use-fetch'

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
  const { data, error, loading } = useFetch<StatusResponse>('/status')
  const {
    status: sessionStatus,
    transientError,
    lastProgressSavedAt,
  } = usePlayerSession()
  const origin = window.location.origin
  // Shown while the server's answer is on its way, or instead of it.
  const pending = loading ? 'Loading…' : `Unavailable: ${error}`

  return (
    <>
      <h1 className="mb-6 text-2xl font-semibold tracking-tight">Status</h1>
      <dl className="divide-y rounded-lg border">
        <Row label="Version">{data ? data.version : pending}</Row>
        <Row label="Player session">
          {PLAYER_SESSION_STATUS_LABEL[sessionStatus]}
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
      </dl>
    </>
  )
}

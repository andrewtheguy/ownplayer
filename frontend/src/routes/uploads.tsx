import { Trash2, Upload as UploadIcon, X } from 'lucide-react'
import { useCallback, useEffect, useRef, useState } from 'react'
import { Link } from 'react-router-dom'
import { BreadcrumbTrail } from '@/components/breadcrumb-trail'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import {
  type ListedUpload,
  type Upload,
  type UploadsResponse,
  uploadAudioPath,
  uploadsApi,
} from '@/lib/api'
import { deleteCachedAudio } from '@/lib/audio-cache'
import { formatAbsolute, formatPosition, formatRelative } from '@/lib/format'
import { useDocumentTitle } from '@/lib/use-document-title'
import { cn } from '@/lib/utils'

// The types the server takes (`audio_type` in crates/ownplayer-server/src/audio.rs).
const EXTENSIONS = ['.m4a', '.ogg', '.mp3']

// The most S3 takes in a single PUT.
const MAX_BYTES = 5 * 1024 ** 3

/** Why a file cannot be uploaded, or null. Found before it is sent. */
function refusal(file: File): string | null {
  const name = file.name.toLowerCase()
  if (!EXTENSIONS.some((extension) => name.endsWith(extension))) {
    return 'not a supported audio file type'
  }
  if (file.size === 0) return 'the file is empty'
  if (file.size > MAX_BYTES) return 'the file is larger than 5 GB'
  return null
}

function errorMessage(e: unknown): string {
  return e instanceof Error ? e.message : String(e)
}

/** The uploads, newest first; `reload` keeps the list shown until the next. */
function useUploads() {
  const [data, setData] = useState<UploadsResponse | null>(null)
  const [error, setError] = useState<string | null>(null)
  // Numbers the requests, so only the latest one's answer is shown.
  const latest = useRef(0)

  const reload = useCallback(() => {
    latest.current += 1
    const request = latest.current
    uploadsApi
      .list()
      .then(({ uploads, truncated }) => {
        if (latest.current !== request) return
        // Keys start with the time, and the server lists them ascending.
        setData({ uploads: uploads.toReversed(), truncated })
        setError(null)
      })
      .catch((e: unknown) => {
        if (latest.current === request) setError(errorMessage(e))
      })
  }, [])

  useEffect(() => {
    reload()
    return () => {
      latest.current += 1
    }
  }, [reload])

  return { data, error, reload }
}

interface QueuedFile {
  id: number
  file: File
  /** Set once it has failed; it then stays only to be seen. */
  error: string | null
}

/** Sends files one at a time, in order, for as long as the page is open. */
function useUploadQueue(onUploaded: () => void) {
  const [queue, setQueue] = useState<QueuedFile[]>([])
  const [fraction, setFraction] = useState(0)
  const nextId = useRef(0)

  const add = useCallback((files: File[]) => {
    const added = files.map((file) => {
      nextId.current += 1
      return { id: nextId.current, file, error: refusal(file) }
    })
    setQueue((prev) => [...prev, ...added])
  }, [])

  /** Take a file off the queue; the one being sent is cancelled. */
  const remove = useCallback((id: number) => {
    setQueue((prev) => prev.filter((q) => q.id !== id))
  }, [])

  const active = queue.find((q) => q.error === null) ?? null
  useEffect(() => {
    if (!active) return
    const controller = new AbortController()
    setFraction(0)
    uploadsApi
      .upload(active.file, controller.signal, setFraction)
      .then(() => {
        onUploaded()
        remove(active.id)
      })
      .catch((e: unknown) => {
        if (controller.signal.aborted) return
        const error = errorMessage(e)
        setQueue((prev) =>
          prev.map((q) => (q.id === active.id ? { ...q, error } : q)),
        )
      })
    return () => controller.abort()
  }, [active, onUploaded, remove])

  // Leaving the site would cancel what is still to be sent.
  const isBusy = active !== null
  useEffect(() => {
    if (!isBusy) return
    const warn = (e: BeforeUnloadEvent) => e.preventDefault()
    window.addEventListener('beforeunload', warn)
    return () => window.removeEventListener('beforeunload', warn)
  }, [isBusy])

  return { queue, activeId: active?.id ?? null, fraction, add, remove }
}

function QueueRow({
  item,
  fraction,
  onRemove,
}: {
  item: QueuedFile
  /** How much of it has been sent, or null while it is not being sent. */
  fraction: number | null
  onRemove: () => void
}) {
  let status: string
  if (item.error !== null) status = `Not uploaded: ${item.error}`
  else if (fraction === null) status = 'Waiting'
  else if (fraction < 1) status = `Uploading… ${Math.floor(fraction * 100)}%`
  else status = 'Finishing…'
  const label = item.error !== null ? 'Dismiss' : 'Cancel upload of'
  return (
    <li className="flex items-center gap-3 px-4 py-3">
      <div className="min-w-0 flex-1">
        <div className="truncate font-medium" title={item.file.name}>
          {item.file.name}
        </div>
        <div
          className={cn(
            'text-sm text-muted-foreground tabular-nums',
            item.error !== null && 'text-destructive',
          )}
        >
          {status}
        </div>
        {fraction !== null && (
          <div className="mt-2 h-1 overflow-hidden rounded-full bg-muted">
            <div
              className="h-full bg-primary transition-[width]"
              style={{ width: `${fraction * 100}%` }}
            />
          </div>
        )}
      </div>
      <Button
        type="button"
        variant="ghost"
        size="icon"
        aria-label={`${label} ${item.file.name}`}
        title={item.error !== null ? 'Dismiss' : 'Cancel'}
        onClick={onRemove}
      >
        <X />
      </Button>
    </li>
  )
}

/** How far an upload was listened to; nothing when it was never played. */
function Listened({ upload }: { upload: ListedUpload }) {
  const { position_ms, duration_ms, completed, last_played_at } = upload
  if (completed) {
    return (
      <div
        className="mt-1 text-xs text-muted-foreground"
        title={last_played_at ? formatAbsolute(last_played_at) : undefined}
      >
        Completed
        {last_played_at ? ` · ${formatRelative(last_played_at)}` : ''}
      </div>
    )
  }
  if (position_ms <= 0 || !duration_ms) return null
  const pct = Math.min(100, (position_ms / duration_ms) * 100)
  return (
    <div className="mt-2">
      <div className="h-1.5 overflow-hidden rounded-full bg-muted">
        <div className="h-full bg-primary" style={{ width: `${pct}%` }} />
      </div>
      <div className="mt-1 text-xs text-muted-foreground tabular-nums">
        {formatPosition(position_ms)} / {formatPosition(duration_ms)}
      </div>
    </div>
  )
}

function DeleteDialog({
  upload,
  onClose,
  onDeleted,
}: {
  upload: Upload | null
  onClose: () => void
  onDeleted: () => void
}) {
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const close = () => {
    if (busy) return
    setError(null)
    onClose()
  }

  const confirm = async (target: Upload) => {
    setBusy(true)
    setError(null)
    try {
      await uploadsApi.remove(target.key)
      deleteCachedAudio(uploadAudioPath(target.key)).catch((e: unknown) => {
        console.warn('Could not drop the cached audio', e)
      })
      onDeleted()
      onClose()
    } catch (e) {
      setError(errorMessage(e))
    } finally {
      setBusy(false)
    }
  }

  return (
    <Dialog
      open={upload !== null}
      onOpenChange={(open) => {
        if (!open) close()
      }}
    >
      <DialogContent>
        {upload && (
          <>
            <DialogHeader>
              <DialogTitle>Delete this upload?</DialogTitle>
              <DialogDescription className="break-words">
                {upload.filename} · uploaded{' '}
                {formatAbsolute(upload.uploaded_at)}
              </DialogDescription>
            </DialogHeader>
            <p className="text-sm text-muted-foreground">
              The file and its saved position are deleted. This cannot be
              undone.
            </p>
            {error && (
              <p role="alert" className="text-sm text-destructive">
                Could not delete it: {error}
              </p>
            )}
            <DialogFooter>
              <Button variant="outline" onClick={close} disabled={busy}>
                Cancel
              </Button>
              <Button
                variant="destructive"
                onClick={() => {
                  void confirm(upload)
                }}
                disabled={busy}
              >
                {busy ? 'Deleting…' : 'Delete'}
              </Button>
            </DialogFooter>
          </>
        )}
      </DialogContent>
    </Dialog>
  )
}

export function UploadsPage() {
  const { data, error, reload } = useUploads()
  const { queue, activeId, fraction, add, remove } = useUploadQueue(reload)
  const [deleteTarget, setDeleteTarget] = useState<Upload | null>(null)
  const [isDragOver, setIsDragOver] = useState(false)
  const inputRef = useRef<HTMLInputElement>(null)

  useDocumentTitle('Uploads')

  if (!data) {
    return error ? (
      <p className="text-destructive">Error: {error}</p>
    ) : (
      <p className="text-muted-foreground">Loading uploads…</p>
    )
  }

  return (
    <div className="mx-auto max-w-3xl space-y-6">
      <BreadcrumbTrail crumbs={[{ label: 'Uploads' }]} />
      <h1 className="text-2xl font-semibold tracking-tight">Uploads</h1>

      <section
        aria-label="Upload audio"
        onDragOver={(e) => {
          e.preventDefault()
          setIsDragOver(true)
        }}
        onDragLeave={() => setIsDragOver(false)}
        onDrop={(e) => {
          e.preventDefault()
          setIsDragOver(false)
          add([...e.dataTransfer.files])
        }}
        className={cn(
          'flex flex-col items-center gap-3 rounded-lg border border-dashed p-6 text-center',
          isDragOver && 'border-primary bg-accent',
        )}
      >
        <input
          ref={inputRef}
          type="file"
          multiple
          accept={EXTENSIONS.join(',')}
          aria-label="Audio files to upload"
          className="hidden"
          onChange={(e) => {
            add([...(e.target.files ?? [])])
            // So that choosing the same file again is a change.
            e.target.value = ''
          }}
        />
        <Button type="button" onClick={() => inputRef.current?.click()}>
          <UploadIcon />
          Choose audio files
        </Button>
        <p className="text-sm text-muted-foreground">
          Or drop them here. {EXTENSIONS.join(' ')}
        </p>
      </section>

      {queue.length > 0 && (
        <section className="space-y-2">
          <ul
            aria-label="Being uploaded"
            className="divide-y rounded-lg border"
          >
            {queue.map((q) => (
              <QueueRow
                key={q.id}
                item={q}
                fraction={q.id === activeId ? fraction : null}
                onRemove={() => remove(q.id)}
              />
            ))}
          </ul>
          {activeId !== null && (
            <p className="text-sm text-muted-foreground">
              Keep this page open until the uploads are done.
            </p>
          )}
        </section>
      )}

      {data.truncated && (
        <div
          role="status"
          className="rounded-md border border-yellow-500/40 bg-yellow-500/10 p-3 text-sm"
        >
          <p className="font-medium">Recent uploads are not shown</p>
          <p className="text-muted-foreground">
            There are more than 1,000 uploads, and only the oldest 1,000 are
            listed. Newer ones, including any you add now, are stored but do not
            show up here until you delete older ones.
          </p>
        </div>
      )}

      {error && (
        <p role="alert" className="text-sm text-destructive">
          Could not refresh the list: {error}
        </p>
      )}

      {data.uploads.length === 0 ? (
        <p className="text-muted-foreground">No uploads yet.</p>
      ) : (
        <ul aria-label="Uploads" className="divide-y rounded-lg border">
          {data.uploads.map((u) => (
            <li key={u.key} className="flex items-center gap-2 pr-2">
              <Link
                to={`/uploads/play?key=${encodeURIComponent(u.key)}`}
                className="min-w-0 flex-1 px-4 py-3 transition-colors hover:bg-accent"
              >
                <div className="truncate font-medium" title={u.filename}>
                  {u.filename}
                </div>
                <div className="text-sm text-muted-foreground">
                  Uploaded{' '}
                  <time dateTime={u.uploaded_at}>
                    {formatAbsolute(u.uploaded_at)}
                  </time>
                </div>
                <Listened upload={u} />
              </Link>
              <Button
                type="button"
                variant="ghost"
                size="icon"
                aria-label={`Delete ${u.filename}`}
                title="Delete"
                onClick={() => setDeleteTarget(u)}
              >
                <Trash2 />
              </Button>
            </li>
          ))}
        </ul>
      )}

      <DeleteDialog
        upload={deleteTarget}
        onClose={() => setDeleteTarget(null)}
        onDeleted={reload}
      />
    </div>
  )
}

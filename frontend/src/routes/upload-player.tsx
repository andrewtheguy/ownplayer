import { useSearchParams } from 'react-router-dom'
import { AudioPlayer } from '@/components/audio-player'
import { BreadcrumbTrail } from '@/components/breadcrumb-trail'
import {
  type UploadsResponse,
  uploadAudioPath,
  uploadProgressPath,
} from '@/lib/api'
import { formatAbsolute } from '@/lib/format'
import { useDocumentTitle } from '@/lib/use-document-title'
import { useFetch } from '@/lib/use-fetch'

export function UploadPlayerPage() {
  const [params] = useSearchParams()
  const key = params.get('key')
  const { data, error, loading } = useFetch<UploadsResponse>('/uploads')
  const upload = data?.uploads.find((u) => u.key === key)

  useDocumentTitle(upload?.filename ?? 'Player')

  if (loading) return <p className="text-muted-foreground">Loading player…</p>
  if (error) return <p className="text-destructive">Error: {error}</p>
  if (!upload) return <p className="text-muted-foreground">Upload not found.</p>

  return (
    <div className="mx-auto max-w-3xl space-y-6">
      <BreadcrumbTrail
        crumbs={[
          { label: 'Uploads', href: '/uploads' },
          { label: upload.filename },
        ]}
      />
      <div className="min-w-0">
        <h1
          className="truncate text-2xl font-semibold tracking-tight"
          title={upload.filename}
        >
          {upload.filename}
        </h1>
        <p className="mt-1 text-sm text-muted-foreground">
          Uploaded {formatAbsolute(upload.uploaded_at)}
        </p>
      </div>
      <AudioPlayer
        key={upload.key}
        source={{
          kind: 'upload',
          audioPath: uploadAudioPath(upload.key),
          progressPath: uploadProgressPath(upload.key),
          title: upload.filename,
          artist: '',
          album: 'Uploads',
          chapters: null,
        }}
      />
    </div>
  )
}

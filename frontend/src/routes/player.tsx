import { useParams } from 'react-router-dom'
import { AudioPlayer } from '@/components/audio-player'
import { BreadcrumbTrail } from '@/components/breadcrumb-trail'
import { ChapterSummaries } from '@/components/chapter-summaries'
import {
  type EpisodeDetail,
  episodeAudioPath,
  episodeProgressPath,
} from '@/lib/api'
import { getEpisodeFileName } from '@/lib/episode-path'
import { useDocumentTitle } from '@/lib/use-document-title'
import { useFetch } from '@/lib/use-fetch'

/** "Show — 2026-04-05", and the episode's own title where it has one. */
function episodeHeading({ show, aired_on, title }: EpisodeDetail): string {
  return [show.name, aired_on, title].filter(Boolean).join(' — ')
}

export function PlayerPage() {
  const { episode_id } = useParams<{ episode_id: string }>()
  const { data, error, loading } = useFetch<EpisodeDetail>(
    `/shows/episodes/${episode_id}`,
  )

  useDocumentTitle(data ? getEpisodeFileName(data) : 'Player')

  if (loading) return <p className="text-muted-foreground">Loading player…</p>
  if (error) return <p className="text-destructive">Error: {error}</p>
  if (!data) {
    return <p className="text-muted-foreground">Episode not found.</p>
  }

  const { show } = data
  const [year, month] = data.aired_on.split('-')
  const filename = getEpisodeFileName(data)
  const crumbs = [
    { label: 'Stations', href: '/stations' },
    {
      label: show.station,
      href: `/stations/${encodeURIComponent(show.station)}`,
    },
    { label: show.name, href: `/shows/${show.id}` },
    { label: year, href: `/shows/${show.id}/${year}` },
    { label: month, href: `/shows/${show.id}/${year}/${month}` },
    { label: filename },
  ]

  return (
    <div className="mx-auto max-w-3xl space-y-6">
      <BreadcrumbTrail crumbs={crumbs} />
      <div className="min-w-0">
        <h1 className="truncate text-2xl font-semibold tracking-tight">
          {filename}
        </h1>
        <p className="mt-1 text-sm text-muted-foreground">
          {episodeHeading(data)}
        </p>
      </div>
      <AudioPlayer
        key={data.id}
        source={{
          kind: 'episode',
          audioPath: episodeAudioPath(data.id),
          progressPath: episodeProgressPath(data.id),
          title: episodeHeading(data),
          artist: show.station,
          album: show.name,
          chapters: data.chapters,
        }}
      />
      <ChapterSummaries key={`summaries-${data.id}`} episodeId={data.id} />
    </div>
  )
}

import { useEffect, useState } from 'react'
import { Link } from 'react-router-dom'
import { BreadcrumbTrail } from '@/components/breadcrumb-trail'
import { EpisodeCard } from '@/components/episode-card'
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
  episodeProgressPath,
  type FavoritesResponse,
  playerApi,
  type RecentEpisode,
  type RecentResponse,
} from '@/lib/api'
import { readStoredToken, usePlayerSession } from '@/lib/playerSession'
import { useDocumentTitle } from '@/lib/use-document-title'
import { useFetch } from '@/lib/use-fetch'

function HomeRow({
  title,
  episodes,
  showProgress,
  onRemove,
}: {
  title: string
  episodes: RecentResponse['episodes']
  showProgress: boolean
  onRemove?: (episode: RecentEpisode) => void
}) {
  if (episodes.length === 0) return null
  return (
    <section>
      <h2 className="mb-3 text-lg font-semibold tracking-tight">{title}</h2>
      <div className="-mx-1 flex gap-3 overflow-x-auto px-1 pb-2">
        {episodes.map((e) => (
          <div key={e.id} className="shrink-0">
            <EpisodeCard
              episode={e}
              showProgress={showProgress}
              onRemove={onRemove ? () => onRemove(e) : undefined}
            />
          </div>
        ))}
      </div>
    </section>
  )
}

const refreshOptions = { refreshInterval: 15000 }

export function HomePage() {
  const favorites = useFetch<FavoritesResponse>(
    '/shows/favorites',
    refreshOptions,
  )
  const inProgress = useFetch<RecentResponse>(
    '/player/in-progress',
    refreshOptions,
  )
  const recent = useFetch<RecentResponse>(
    '/player/recent-completed',
    refreshOptions,
  )

  // Episodes the user has removed here. They stay hidden while a response
  // still has them (the DELETE may not have landed, or the refresh started
  // before the click), and are forgotten once the server stops returning them.
  const [removed, setRemoved] = useState<ReadonlySet<number>>(new Set())
  useEffect(() => {
    if (!inProgress.data) return
    const serverIds = new Set(inProgress.data.episodes.map((e) => e.id))
    setRemoved((prev) => {
      const kept = new Set([...prev].filter((id) => serverIds.has(id)))
      return kept.size === prev.size ? prev : kept
    })
  }, [inProgress.data])
  const hide = (id: number, hidden: boolean) => {
    setRemoved((prev) => {
      const next = new Set(prev)
      if (hidden) next.add(id)
      else next.delete(id)
      return next
    })
  }

  const [dismissTarget, setDismissTarget] = useState<RecentEpisode | null>(null)
  const [dismissBusy, setDismissBusy] = useState(false)
  const { noteProgressSaved } = usePlayerSession()
  const dismissSessionToken = dismissTarget ? readStoredToken() : null

  const handleRemoveInProgress = (episode: RecentEpisode) => {
    setDismissTarget(episode)
  }

  const closeDismissDialog = () => {
    if (dismissBusy) return
    setDismissTarget(null)
  }

  const runDismiss = async (
    episode: RecentEpisode,
    token: string,
    action: 'delete' | 'complete',
  ) => {
    setDismissBusy(true)
    hide(episode.id, true)
    try {
      if (action === 'delete') {
        await playerApi.deleteProgress(episode.id, token)
      } else {
        await playerApi.progress(
          episodeProgressPath(episode.id),
          token,
          episode.position_ms,
          episode.duration_ms,
          true,
        )
        noteProgressSaved(token)
      }
      setDismissTarget(null)
    } catch (err) {
      console.error('Failed to dismiss Continue listening entry', err)
      hide(episode.id, false)
    } finally {
      setDismissBusy(false)
    }
  }

  useDocumentTitle('Home')

  const favoriteShows = favorites.data?.favorites ?? []
  const inProgressEpisodes = (inProgress.data?.episodes ?? []).filter(
    (e) => !removed.has(e.id),
  )
  const recentEpisodes = recent.data?.episodes ?? []
  const loading = favorites.loading || inProgress.loading || recent.loading
  const error = favorites.error ?? inProgress.error ?? recent.error
  const empty =
    favoriteShows.length === 0 &&
    inProgressEpisodes.length === 0 &&
    recentEpisodes.length === 0

  return (
    <div className="space-y-8">
      <BreadcrumbTrail crumbs={[{ label: 'Home' }]} />

      {!empty ? null : loading ? (
        <p className="text-muted-foreground">Loading…</p>
      ) : error ? (
        <p className="text-destructive">Error: {error}</p>
      ) : (
        <p className="text-muted-foreground">
          Nothing listened to yet.{' '}
          <Link
            to="/stations"
            className="text-foreground underline underline-offset-4"
          >
            Browse the stations
          </Link>{' '}
          to pick an episode.
        </p>
      )}

      {favoriteShows.length > 0 ? (
        <section>
          <h2 className="mb-3 text-lg font-semibold tracking-tight">
            Favorites
          </h2>
          <div className="-mx-1 flex gap-3 overflow-x-auto px-1 pb-2">
            {favoriteShows.map((f) => (
              <Link
                key={f.id}
                to={`/favorites/${f.id}`}
                className="block min-w-[16rem] shrink-0 rounded-lg border bg-card p-4 transition-colors hover:bg-accent"
              >
                <div className="text-xs uppercase tracking-wide text-muted-foreground">
                  {f.station}
                </div>
                <div className="mt-1 truncate font-medium">{f.name}</div>
                <div className="mt-0.5 text-sm text-muted-foreground">
                  {f.episode_count}{' '}
                  {f.episode_count === 1 ? 'episode' : 'episodes'}
                </div>
                {f.latest_aired_on ? (
                  <div className="mt-0.5 text-xs text-muted-foreground">
                    Latest: {f.latest_aired_on}
                  </div>
                ) : null}
              </Link>
            ))}
          </div>
        </section>
      ) : null}

      <HomeRow
        title="Continue listening"
        episodes={inProgressEpisodes}
        showProgress
        onRemove={handleRemoveInProgress}
      />
      <HomeRow
        title="Recently Completed"
        episodes={recentEpisodes}
        showProgress={false}
      />

      <Dialog
        open={dismissTarget !== null}
        onOpenChange={(open) => {
          if (!open) closeDismissDialog()
        }}
      >
        <DialogContent>
          {dismissTarget ? (
            dismissSessionToken ? (
              <>
                <DialogHeader>
                  <DialogTitle>Dismiss from Continue listening</DialogTitle>
                  <DialogDescription>
                    {dismissTarget.show_name} · {dismissTarget.aired_on}
                    {dismissTarget.title ? ` · ${dismissTarget.title}` : ''}
                  </DialogDescription>
                </DialogHeader>
                <p className="text-sm text-muted-foreground">
                  Mark this episode as completed, or delete your saved progress
                  entirely.
                </p>
                <DialogFooter>
                  <Button
                    variant="outline"
                    onClick={closeDismissDialog}
                    disabled={dismissBusy}
                  >
                    Cancel
                  </Button>
                  <Button
                    variant="destructive"
                    onClick={() => {
                      void runDismiss(
                        dismissTarget,
                        dismissSessionToken,
                        'delete',
                      )
                    }}
                    disabled={dismissBusy}
                  >
                    Delete progress
                  </Button>
                  <Button
                    onClick={() => {
                      void runDismiss(
                        dismissTarget,
                        dismissSessionToken,
                        'complete',
                      )
                    }}
                    disabled={dismissBusy}
                  >
                    Mark as completed
                  </Button>
                </DialogFooter>
              </>
            ) : (
              <>
                <DialogHeader>
                  <DialogTitle>No active player session</DialogTitle>
                  <DialogDescription>
                    Only the currently-active player can change playback state.
                  </DialogDescription>
                </DialogHeader>
                <p className="text-sm text-muted-foreground">
                  Open this episode and click{' '}
                  <span className="font-medium">Take over playback</span> to
                  claim the session, then come back to dismiss it.
                </p>
                <DialogFooter>
                  <Button variant="outline" onClick={closeDismissDialog}>
                    Close
                  </Button>
                </DialogFooter>
              </>
            )
          ) : null}
        </DialogContent>
      </Dialog>
    </div>
  )
}

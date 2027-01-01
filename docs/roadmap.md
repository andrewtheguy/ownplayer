# Roadmap

Not started, in no order.

- **Windows server.** Releases have the server for Linux and macOS only. On
  Windows, it (`ownplayer server` and `ownplayer index`) is neither built nor
  tested. Build it, test it there, and add `ownplayer-server-windows-amd64.zip`
  to the release.
- **Audiobooks.** The only kind of indexed audio so far is the show: open-ended,
  with new episodes from time to time, each tied to the date it aired. An
  audiobook is closed-ended: it is complete as it is, and its parts have an
  order but no date or time of day. Support it as a kind of its own beside
  shows, to browse by book and listen to from beginning to end.
- **Podcasts, and media like them.** The shows so far are mostly long
  recordings with many chapters, and the players are made for that: one episode
  is chosen, downloaded, and listened to for a long time, so a download per
  episode fits. A podcast can instead have many short episodes, where choosing
  and waiting for each one gets in the way. Support them as a kind of their own
  beside shows, either pulled from a podcast's URL (its feed) or as many short
  episodes already in the storage, with a way to play that suits them: going on
  from one episode to the next without a wait for a download in between.
- **Connection health on the player.** Show on the player itself whether it is
  in touch with the server, so that a failure is seen where one is listening,
  without opening Status and working it out from "Last synced". Base it on what
  is already sent: the progress saves while playing, and the check of the
  player session every 30 seconds. The desktop client's badge says "Offline"
  only when a save, a take-over or a download cannot reach the server. A save
  the server answers with an error leaves it at "Active", and so does a failed
  check, so while paused a lost connection does not show at all. Tell apart at
  least: in touch, failing for a moment, and failing for long enough that
  progress is not being saved to the server. The desktop client first.
- **Local network discovery on iOS.** Over P2P the iOS app finds the server
  through n0's address lookup alone, so it cannot use a server on its own
  network without the internet: iroh's mDNS sends raw multicast, which iOS
  refuses without a special entitlement. Work around it with the system's own
  Bonjour browser, which needs only the local network permission and the
  service type (`_irohv1._udp`) in `NSBonjourServices`: the app in
  `../ownplayer-ios` looks for the instance named after its server's endpoint
  ID (in base32 there, not hex), resolves it to local IP addresses and a port,
  and passes those through the C interface to `ownplayer-core`, which dials the
  endpoint ID with them (`EndpointAddr`). iroh still checks that the server
  holds that ID's key, so a false announcement leads nowhere. The address
  lookup and relays stay for when nothing is found, or the addresses found do
  not answer. Browse again when the network changes, as the addresses are then
  others.

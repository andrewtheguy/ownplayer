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

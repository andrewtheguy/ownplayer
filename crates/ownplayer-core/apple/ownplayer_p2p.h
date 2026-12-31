// The C interface of the OwnPlayer P2P client core (crates/ownplayer-core,
// src/ffi.rs). Written by hand: change it together with that file.
//
// Every call blocks until it is done, so make them off the main thread, and
// never run another call on a session while ownplayer_p2p_stop frees it.
//
// Strings are NUL-terminated UTF-8. Free one a function here returned with
// ownplayer_p2p_free_string.

#ifndef OWNPLAYER_P2P_H
#define OWNPLAYER_P2P_H

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// A running session.
typedef struct OwnPlayerP2PSession OwnPlayerP2PSession;

// The codes ownplayer_p2p_wait_connected and ownplayer_p2p_state return.
enum {
    OWNPLAYER_P2P_CONNECTING = 0,
    OWNPLAYER_P2P_CONNECTED = 1,
    OWNPLAYER_P2P_UNREACHABLE = 2,
};

// Log to stderr. Safe to call more than once.
void ownplayer_p2p_init_logging(void);

// Whether server_id is a well-formed endpoint ID (64 hex characters).
bool ownplayer_p2p_is_endpoint_id(const char *server_id);

// A new secret key for ownplayer_p2p_start (64 hex characters). Make one at
// sign-in and keep it until sign-out.
char *ownplayer_p2p_generate_secret_key(void);

// Start a session towards the server server_id, as the endpoint of secret_key:
// binds the loopback bridge and the iroh endpoint, without contacting the
// server yet. Returns NULL on failure, with a message in *error when error is
// not NULL.
OwnPlayerP2PSession *ownplayer_p2p_start(const char *server_id, const char *secret_key,
                                       char **error);

// The loopback port to send requests to: http://127.0.0.1:<port>. They are
// the same requests, with the same Authorization header, as over a URL.
uint16_t ownplayer_p2p_port(const OwnPlayerP2PSession *session);

// Connect to the server now and wait up to timeout_ms for the outcome.
int32_t ownplayer_p2p_wait_connected(const OwnPlayerP2PSession *session, uint32_t timeout_ms);

// Where the connection stands, without waiting.
int32_t ownplayer_p2p_state(const OwnPlayerP2PSession *session);

// Where the connection stands, how long it has been up and how it reaches the
// server right now, as JSON, for a status view:
//   { "state": "connecting" | "connected" | "unreachable",
//     "connected_ms": 83000,
//     "previous_connected_ms": null,
//     "paths": [ { "kind": "direct" | "relay" | "other",
//                  "display": "Direct 192.0.2.7:52186 (rtt 12ms)",
//                  "selected": true } ] }
// connected_ms is how long the connection has been up, null unless connected;
// previous_connected_ms is how long the last connection that ended was up,
// null when none has ended in this session. paths has every open path of the
// connection, empty unless connected; selected marks the one traffic goes
// over. A snapshot: it neither connects nor waits.
char *ownplayer_p2p_connection(const OwnPlayerP2PSession *session);

// Tell the session the device's network changed.
void ownplayer_p2p_network_changed(const OwnPlayerP2PSession *session);

// Stop the session and free it. NULL is ignored.
void ownplayer_p2p_stop(OwnPlayerP2PSession *session);

// Free a string a function here returned. NULL is ignored.
void ownplayer_p2p_free_string(char *text);

#ifdef __cplusplus
}
#endif

#endif

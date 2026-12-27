// The C interface of the s3player P2P client core (crates/s3player-p2p,
// src/ffi.rs). Written by hand: change it together with that file.
//
// Every call blocks until it is done, so make them off the main thread, and
// never run another call on a session while s3player_p2p_stop frees it.
//
// Strings are NUL-terminated UTF-8. Free one a function here returned with
// s3player_p2p_free_string.

#ifndef S3PLAYER_P2P_H
#define S3PLAYER_P2P_H

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// A running session.
typedef struct S3PlayerP2PSession S3PlayerP2PSession;

// The codes s3player_p2p_wait_connected and s3player_p2p_state return.
enum {
    S3PLAYER_P2P_CONNECTING = 0,
    S3PLAYER_P2P_CONNECTED = 1,
    S3PLAYER_P2P_UNREACHABLE = 2,
    // A quiet session let its connection go, and the next request connects.
    // Only s3player_p2p_state returns it.
    S3PLAYER_P2P_IDLE = 3,
};

// Log to stderr. Safe to call more than once.
void s3player_p2p_init_logging(void);

// Whether server_id is a well-formed endpoint ID (64 hex characters).
bool s3player_p2p_is_endpoint_id(const char *server_id);

// A new secret key for s3player_p2p_start (64 hex characters). Make one at
// sign-in and keep it until sign-out.
char *s3player_p2p_generate_secret_key(void);

// Start a session towards the server server_id, as the endpoint of secret_key:
// binds the loopback bridge and the iroh endpoint, without contacting the
// server yet. mdns also looks the server up on the local network (ignored on
// iOS). Returns NULL on failure, with a message in *error when error is not
// NULL.
S3PlayerP2PSession *s3player_p2p_start(const char *server_id, const char *secret_key, bool mdns,
                                       char **error);

// The loopback port to send requests to: http://127.0.0.1:<port>. They are
// the same requests, with the same Authorization header, as over a URL.
uint16_t s3player_p2p_port(const S3PlayerP2PSession *session);

// Connect to the server now and wait up to timeout_ms for the outcome.
int32_t s3player_p2p_wait_connected(const S3PlayerP2PSession *session, uint32_t timeout_ms);

// Where the connection stands, without waiting.
int32_t s3player_p2p_state(const S3PlayerP2PSession *session);

// Where the connection stands, how long it has been up and how it reaches the
// server right now, as JSON, for a status view:
//   { "state": "connecting" | "connected" | "unreachable" | "idle",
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
char *s3player_p2p_connection(const S3PlayerP2PSession *session);

// Make the session quiet, or end that. A quiet session lets its connection and
// its endpoint go once nothing has crossed the bridge for 2 seconds, instead
// of keeping them alive with a packet every few seconds, and makes them again
// for the next request, which waits for that. For an app that asks for little
// for a while and would rather let the radio sleep: playing in the background.
// Ending the quiet connects nothing by itself; s3player_p2p_wait_connected
// does. A session starts not quiet.
void s3player_p2p_set_quiet(const S3PlayerP2PSession *session, bool quiet);

// Tell the session the device's network changed.
void s3player_p2p_network_changed(const S3PlayerP2PSession *session);

// Stop the session and free it. NULL is ignored.
void s3player_p2p_stop(S3PlayerP2PSession *session);

// Free a string a function here returned. NULL is ignored.
void s3player_p2p_free_string(char *text);

#ifdef __cplusplus
}
#endif

#endif

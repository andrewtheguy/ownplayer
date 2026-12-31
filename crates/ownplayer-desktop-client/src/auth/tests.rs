use std::cell::Cell;
use std::future::pending;
use std::rc::Rc;
use std::time::Duration;

use ownplayer_desktop_base::testing::{run, wait_until};

use super::*;
use crate::testing::{FakeP2p, FakeServer, MemorySettings, Reply};

const SERVER_ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn login_server() -> FakeServer {
    FakeServer::new(|call| {
        if call.path == "/api/v1/auth/login" {
            return if call.body.contains("\"pw\"") {
                Reply::json(r#"{"token":"site-token"}"#)
            } else {
                Reply::Status(401)
            };
        }
        Reply::ok()
    })
}

fn timings() -> AuthTimings {
    AuthTimings {
        heartbeat_interval: Duration::from_secs(3600),
        ..AuthTimings::default()
    }
}

fn auth(settings: &Rc<MemorySettings>, server: &FakeServer) -> Rc<Auth> {
    auth_over(settings, server, Rc::new(FakeP2p::bridged_to(server)))
}

fn auth_over(settings: &Rc<MemorySettings>, server: &FakeServer, p2p: Rc<FakeP2p>) -> Rc<Auth> {
    Auth::new(
        settings.clone(),
        server.client(),
        p2p,
        timings(),
        Changes::new(),
    )
}

/// Settings of a URL sign-in to `server`.
fn signed_in(server: &FakeServer) -> Rc<MemorySettings> {
    let settings = Rc::new(MemorySettings::default());
    settings.set(keys::HOST, Some(server.url().as_str()));
    settings.set(keys::TOKEN, Some("site-token"));
    settings
}

/// Settings of a P2P sign-in.
fn signed_in_over_p2p() -> Rc<MemorySettings> {
    let settings = Rc::new(MemorySettings::default());
    settings.set(keys::MODE, Some("p2p"));
    settings.set(keys::P2P_SERVER_ID, Some(SERVER_ID));
    settings.set(keys::TOKEN, Some("site-token"));
    settings
}

#[test]
fn signing_in_by_url_stores_the_host_and_token() {
    run(async {
        let settings = Rc::new(MemorySettings::default());
        let server = login_server();
        let auth = auth(&settings, &server);
        auth.set_host_text(&format!(
            " {} ",
            server.url().as_str().trim_end_matches('/')
        ));
        auth.set_password_text("pw");

        auth.login().await;

        assert!(auth.is_authenticated());
        assert_eq!(auth.error_message(), None);
        assert_eq!(auth.password_text(), "");
        assert_eq!(settings.get(keys::MODE).as_deref(), Some("url"));
        assert_eq!(
            settings.get(keys::HOST).as_deref(),
            Some(server.url().as_str())
        );
        assert_eq!(settings.get(keys::TOKEN).as_deref(), Some("site-token"));
        assert!(auth.create_client().is_some());
    });
}

#[test]
fn a_wrong_password_says_so_and_signs_nothing_in() {
    run(async {
        let settings = Rc::new(MemorySettings::default());
        let server = login_server();
        let auth = auth(&settings, &server);
        auth.set_host_text(server.url().as_str());
        auth.set_password_text("nope");

        auth.login().await;

        assert!(!auth.is_authenticated());
        assert_eq!(auth.error_message().as_deref(), Some("Incorrect password."));
        assert_eq!(settings.get(keys::TOKEN), None);
        assert!(!auth.is_logging_in());
    });
}

#[test]
fn a_host_that_is_not_an_http_url_is_refused_before_any_request() {
    run(async {
        for host in ["localhost:8010", "ftp://host", ""] {
            let server = login_server();
            let auth = auth(&Rc::new(MemorySettings::default()), &server);
            auth.set_host_text(host);
            auth.set_password_text("pw");

            auth.login().await;

            assert_eq!(
                auth.error_message().as_deref(),
                Some("Enter a valid https:// host URL.")
            );
            assert!(server.calls().is_empty());
        }
    });
}

#[test]
fn signing_in_over_p2p_keeps_the_key_it_succeeded_with_and_not_the_bridge_address() {
    run(async {
        let settings = Rc::new(MemorySettings::default());
        let server = login_server();
        let p2p = Rc::new(FakeP2p::bridged_to(&server));
        let auth = auth_over(&settings, &server, p2p.clone());
        auth.set_mode(ConnectionMode::P2p);
        auth.set_server_id_text(&SERVER_ID.to_uppercase());
        auth.set_password_text("pw");

        auth.login().await;

        assert!(auth.is_authenticated());
        assert_eq!(auth.host(), Some(p2p.bridge.clone()));
        assert_eq!(settings.get(keys::MODE).as_deref(), Some("p2p"));
        assert_eq!(
            settings.get(keys::P2P_SERVER_ID).as_deref(),
            Some(SERVER_ID)
        );
        let starts = p2p.starts.borrow().clone();
        assert_eq!(starts.len(), 1);
        assert_eq!(
            settings.get(keys::P2P_SECRET_KEY),
            Some(starts[0].1.clone())
        );
        assert_eq!(settings.get(keys::HOST), None);
        let calls = server.calls();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].path.starts_with("/api/v1/auth/login"));
    });
}

#[test]
fn an_unreachable_p2p_server_is_reported_as_that_and_the_session_stopped() {
    run(async {
        let server = login_server();
        let p2p = Rc::new(FakeP2p::bridged_to(&server));
        p2p.reachable.set(false);
        let auth = auth_over(&Rc::new(MemorySettings::default()), &server, p2p.clone());
        auth.set_mode(ConnectionMode::P2p);
        auth.set_server_id_text(SERVER_ID);
        auth.set_password_text("pw");

        auth.login().await;

        assert!(!auth.is_authenticated());
        assert!(
            auth.error_message()
                .unwrap()
                .starts_with("Could not reach the server.")
        );
        assert_eq!(p2p.stops.get(), 1);
        assert!(server.calls().is_empty());
    });
}

#[test]
fn a_stored_p2p_sign_in_starts_its_bridge_at_launch_under_the_stored_key() {
    run(async {
        let settings = signed_in_over_p2p();
        settings.set(keys::P2P_SECRET_KEY, Some("stored-key"));
        let server = login_server();
        let p2p = Rc::new(FakeP2p::bridged_to(&server));

        let auth = auth_over(&settings, &server, p2p.clone());

        assert!(auth.is_authenticated());
        wait_until(|| auth.host().is_some(), "the bridge's address").await;
        assert!(!auth.is_starting_p2p());
        assert_eq!(
            *p2p.starts.borrow(),
            [(SERVER_ID.to_owned(), "stored-key".to_owned())]
        );
    });
}

#[test]
fn a_sign_in_given_without_a_key_gets_one_made_and_kept() {
    run(async {
        let settings = signed_in_over_p2p();
        let server = login_server();
        let p2p = Rc::new(FakeP2p::bridged_to(&server));

        let auth = auth_over(&settings, &server, p2p.clone());

        wait_until(|| auth.host().is_some(), "the bridge's address").await;
        let starts = p2p.starts.borrow().clone();
        assert_eq!(starts.len(), 1);
        assert_eq!(
            settings.get(keys::P2P_SECRET_KEY),
            Some(starts[0].1.clone())
        );
    });
}

#[test]
fn a_bridge_that_cannot_start_leaves_no_host_and_the_error() {
    run(async {
        let settings = signed_in_over_p2p();
        let server = login_server();
        let p2p = Rc::new(FakeP2p::bridged_to(&server));
        *p2p.start_error.borrow_mut() = Some("no socket".to_owned());

        let auth = auth_over(&settings, &server, p2p);

        wait_until(|| auth.p2p_start_error().is_some(), "the start error").await;
        assert_eq!(
            auth.p2p_start_error().as_deref(),
            Some("Could not start P2P: no socket")
        );
        assert_eq!(auth.host(), None);
        assert!(!auth.is_starting_p2p());
    });
}

#[test]
fn a_stored_player_session_is_validated_at_launch_and_cleared_when_displaced() {
    run(async {
        let server = FakeServer::new(|_| Reply::Status(409));
        let settings = signed_in(&server);
        settings.set(keys::PLAYER_SESSION_TOKEN, Some("stale"));

        let auth = auth(&settings, &server);

        assert!(auth.is_validating_player_session());
        wait_until(
            || !auth.is_validating_player_session(),
            "the validation to end",
        )
        .await;
        assert_eq!(auth.player_session_token(), None);
        assert_eq!(auth.player_session_validation_error(), None);
        assert_eq!(settings.get(keys::PLAYER_SESSION_TOKEN), None);
        let calls = server.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].player_session.as_deref(), Some("stale"));
        assert!(auth.is_authenticated());
    });
}

#[test]
fn a_validation_that_fails_offers_retry_or_clear() {
    run(async {
        let server = FakeServer::new(|_| Reply::Drop);
        let settings = signed_in(&server);
        settings.set(keys::PLAYER_SESSION_TOKEN, Some("kept"));

        let auth = auth(&settings, &server);

        wait_until(
            || auth.player_session_validation_error().is_some(),
            "the validation error",
        )
        .await;
        assert_eq!(auth.player_session_token().as_deref(), Some("kept"));

        auth.clear_and_continue_player_session();
        assert_eq!(auth.player_session_token(), None);
        assert_eq!(auth.player_session_validation_error(), None);
        assert!(!auth.is_validating_player_session());
    });
}

/// A URL sign-in that holds the player session "p1", with a short session
/// check.
fn signed_in_with_session(server: &FakeServer) -> Rc<Auth> {
    let auth = Auth::new(
        signed_in(server),
        server.client(),
        Rc::new(FakeP2p::default()),
        AuthTimings {
            session_check_timeout: Duration::from_millis(100),
            ..timings()
        },
        Changes::new(),
    );
    auth.set_player_session_token(Some("p1"));
    auth
}

#[test]
fn the_session_check_says_who_holds_the_session() {
    run(async {
        let status = Rc::new(Cell::new(200));
        let answered = status.clone();
        let server = FakeServer::new(move |_| match answered.get() {
            200 => Reply::ok(),
            status => Reply::Status(status),
        });
        let auth = signed_in_with_session(&server);

        assert_eq!(auth.check_player_session().await, PlayerSessionCheck::Held);
        let validations = server.calls_to("POST", "/player/session/validate");
        assert_eq!(validations.len(), 1);
        assert_eq!(validations[0].player_session.as_deref(), Some("p1"));
        assert_eq!(auth.player_session_token().as_deref(), Some("p1"));

        // Another device claimed it: the token goes.
        status.set(409);
        assert_eq!(
            auth.check_player_session().await,
            PlayerSessionCheck::Displaced
        );
        assert_eq!(auth.player_session_token(), None);

        // With no token there is nothing to ask about.
        let asked = server.calls().len();
        assert_eq!(
            auth.check_player_session().await,
            PlayerSessionCheck::Unknown
        );
        assert_eq!(server.calls().len(), asked);
    });
}

#[test]
fn a_session_check_without_an_answer_learns_nothing_and_keeps_the_token() {
    run(async {
        let offline = Rc::new(Cell::new(false));
        let is_offline = offline.clone();
        let server = FakeServer::new(move |_| {
            if is_offline.get() {
                Reply::Drop
            } else {
                Reply::ok()
            }
        });
        let auth = signed_in_with_session(&server);

        server.hold(|_| Box::pin(pending()));
        assert_eq!(
            auth.check_player_session().await,
            PlayerSessionCheck::Unknown
        );
        assert_eq!(auth.player_session_token().as_deref(), Some("p1"));

        server.hold_nothing();
        offline.set(true);
        assert_eq!(
            auth.check_player_session().await,
            PlayerSessionCheck::Unknown
        );
        assert_eq!(auth.player_session_token().as_deref(), Some("p1"));
        assert!(auth.is_authenticated());
    });
}

#[test]
fn an_unauthorized_heartbeat_signs_out() {
    run(async {
        let server = FakeServer::new(|_| Reply::Status(401));
        let settings = signed_in(&server);
        let auth = auth(&settings, &server);
        auth.set_player_session_token(Some("p1"));
        let signed_out = Rc::new(Cell::new(0));
        let counter = signed_out.clone();
        auth.on_event(Rc::new(move |event| {
            if event == AuthEvent::SignedOut {
                counter.set(counter.get() + 1);
            }
        }));

        assert_eq!(
            auth.check_player_session().await,
            PlayerSessionCheck::Unknown
        );

        assert!(!auth.is_authenticated());
        assert_eq!(signed_out.get(), 1);
        assert_eq!(settings.get(keys::TOKEN), None);
        // The host stays for the sign-in screen's field.
        assert_eq!(auth.host_text(), server.url().as_str());
    });
}

#[test]
fn a_version_mismatch_ends_the_session_and_says_why() {
    run(async {
        let server = FakeServer::new(|_| Reply::Status(400));
        let auth = auth(&signed_in(&server), &server);

        let error = auth.create_client().unwrap().status().await.unwrap_err();

        assert_eq!(error.kind, ApiErrorKind::UnsupportedApiVersion);
        assert!(!auth.is_authenticated());
        assert_eq!(
            auth.error_message().as_deref(),
            Some(UNSUPPORTED_API_VERSION_MESSAGE)
        );
    });
}

#[test]
fn signing_out_of_p2p_drops_the_key_and_stops_the_session_but_keeps_the_endpoint_id_field() {
    run(async {
        let settings = Rc::new(MemorySettings::default());
        let server = login_server();
        let p2p = Rc::new(FakeP2p::bridged_to(&server));
        let auth = auth_over(&settings, &server, p2p.clone());
        auth.set_mode(ConnectionMode::P2p);
        auth.set_server_id_text(SERVER_ID);
        auth.set_password_text("pw");
        auth.login().await;

        auth.logout();

        assert!(!auth.is_authenticated());
        assert_eq!(auth.host(), None);
        assert_eq!(settings.get(keys::P2P_SECRET_KEY), None);
        assert_eq!(auth.server_id_text(), SERVER_ID);
        assert_eq!(p2p.stops.get(), 1);
    });
}

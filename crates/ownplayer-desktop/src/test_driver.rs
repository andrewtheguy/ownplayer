//! A door for the end-to-end scenario scripts (`scripts/desktop`), in a build
//! with the `test-driver` feature only: started with `OWNPLAYER_TEST_PORT` set,
//! the app answers on that loopback port. One JSON request on a line, one
//! JSON answer on a line:
//!
//! | Request | Answer |
//! |---|---|
//! | `{"op":"find","id":"…"}` | `elements`: label, value, enabled, … of each match |
//! | `{"op":"invoke","id":"…"}` | presses the control, by its accessibility action |
//! | `{"op":"click","id":"…"}` | clicks the middle of the control with the pointer |
//! | `{"op":"set","id":"…","value":"…"}` | a field's text or a slider's value |
//! | `{"op":"key","text":"p","modifiers":["control"]}` | a key press in the window |
//! | `{"op":"upload","paths":["…"]}` | uploads files, as if chosen in the system's dialog |
//! | `{"op":"ids"}` | `ids`: every accessible id on screen |
//! | `{"op":"window"}` | `visible`, `minimized`, `width`, `height` |
//! | `{"op":"minimize"}` | minimizes the window |
//! | `{"op":"close"}` | presses the window's close button |
//! | `{"op":"quit"}` | what Cmd+Q does on a Mac, and Quit in the tray's menu on Windows |
//! | `{"op":"resize","width":520,"height":640}` | asks for that size, in logical pixels |
//! | `{"op":"screenshot"}` | `width`, `height`, `rgba` (base64) |
//!
//! Every answer has `ok`; a failed one has `error`.

use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc;

use anyhow::{Context, anyhow, bail};
use base64::Engine;
use ownplayer_desktop_window::command::Command;
use ownplayer_desktop_window::{AppWindow, probe};
use serde::Deserialize;
use serde_json::{Value, json};
use slint::ComponentHandle;
use tokio::sync::mpsc::UnboundedSender;

/// The variable that holds the port to answer on.
pub const PORT_ENV: &str = "OWNPLAYER_TEST_PORT";

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Request {
    Find {
        id: String,
    },
    Invoke {
        id: String,
    },
    Click {
        id: String,
    },
    Set {
        id: String,
        value: String,
    },
    Key {
        text: String,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    Upload {
        paths: Vec<PathBuf>,
    },
    Ids,
    Window,
    Minimize,
    Close,
    Quit,
    Resize {
        width: f32,
        height: f32,
    },
    Screenshot,
}

/// Start answering if the environment asks for it.
pub fn start(window: &AppWindow, commands: UnboundedSender<Command>) -> anyhow::Result<()> {
    let Some(port) = std::env::var(PORT_ENV).ok().filter(|port| !port.is_empty()) else {
        return Ok(());
    };
    let port: u16 = port.parse().with_context(|| format!("{PORT_ENV}={port}"))?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .with_context(|| format!("cannot listen on port {port}"))?;
    log::warn!("Test driver listening on 127.0.0.1:{port} (testing only)");
    let window = window.as_weak();
    std::thread::Builder::new()
        .name("test-driver".to_owned())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let (window, commands) = (window.clone(), commands.clone());
                let _ = std::thread::Builder::new()
                    .name("test-driver-connection".to_owned())
                    .spawn(move || serve(stream, &window, &commands));
            }
        })
        .context("cannot start the test driver")?;
    Ok(())
}

fn serve(stream: TcpStream, window: &slint::Weak<AppWindow>, commands: &UnboundedSender<Command>) {
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else {
            return;
        };
        let answer = match answer(&line, window, commands) {
            Ok(mut answer) => {
                answer["ok"] = json!(true);
                answer
            }
            Err(error) => json!({"ok": false, "error": format!("{error:#}")}),
        };
        if writeln!(writer, "{answer}").is_err() {
            return;
        }
    }
}

/// Answer one request, on the window's thread.
fn answer(
    line: &str,
    window: &slint::Weak<AppWindow>,
    commands: &UnboundedSender<Command>,
) -> anyhow::Result<Value> {
    let request: Request = serde_json::from_str(line).context("not a request")?;
    if let Request::Upload { paths } = request {
        let _ = commands.send(Command::Upload(paths));
        return Ok(json!({}));
    }
    let (reply, answered) = mpsc::channel();
    window
        .upgrade_in_event_loop(move |window| {
            let _ = reply.send(handle(&window, request));
        })
        .map_err(|_| anyhow!("the window is gone"))?;
    answered.recv().context("the window did not answer")?
}

fn handle(window: &AppWindow, request: Request) -> anyhow::Result<Value> {
    match request {
        Request::Find { id } => {
            let elements: Vec<Value> = probe::find_all(window, &id)
                .iter()
                .map(|element| {
                    let position = element.absolute_position();
                    let size = element.size();
                    json!({
                        "label": probe::label(element),
                        "value": element.accessible_value().map(|value| value.to_string()),
                        "enabled": probe::enabled(element),
                        "checked": element.accessible_checked(),
                        "minimum": element.accessible_value_minimum(),
                        "maximum": element.accessible_value_maximum(),
                        "opacity": element.computed_opacity(),
                        "x": position.x,
                        "y": position.y,
                        "width": size.width,
                        "height": size.height,
                    })
                })
                .collect();
            Ok(json!({ "elements": elements }))
        }
        Request::Invoke { id } => {
            let element = probe::find(window, &id).ok_or_else(|| anyhow!("no element {id}"))?;
            if !probe::enabled(&element) {
                bail!("{id} is disabled");
            }
            element.invoke_accessible_default_action();
            Ok(json!({}))
        }
        Request::Click { id } => {
            let element = probe::find(window, &id).ok_or_else(|| anyhow!("no element {id}"))?;
            if !probe::enabled(&element) {
                bail!("{id} is disabled");
            }
            probe::click(window, &element)?;
            Ok(json!({}))
        }
        Request::Set { id, value } => {
            let element = probe::find(window, &id).ok_or_else(|| anyhow!("no element {id}"))?;
            if !probe::enabled(&element) {
                bail!("{id} is disabled");
            }
            element.set_accessible_value(value);
            Ok(json!({}))
        }
        Request::Key { text, modifiers } => {
            let modifiers: Vec<&str> = modifiers.iter().map(String::as_str).collect();
            probe::press_key(window, &text, &modifiers)?;
            Ok(json!({}))
        }
        Request::Upload { .. } => bail!("not for the window"),
        Request::Ids => Ok(json!({ "ids": probe::ids(window) })),
        Request::Window => {
            let window = window.window();
            let size = window.size();
            Ok(json!({
                "visible": window.is_visible(),
                "minimized": window.is_minimized(),
                "width": size.width,
                "height": size.height,
            }))
        }
        Request::Minimize => {
            window.window().set_minimized(true);
            Ok(json!({}))
        }
        Request::Close => {
            window
                .window()
                .dispatch_event_with_result(slint::platform::WindowEvent::CloseRequested)?;
            Ok(json!({}))
        }
        Request::Quit => {
            crate::desktop::press_quit()?;
            Ok(json!({}))
        }
        Request::Resize { width, height } => {
            window
                .window()
                .set_size(slint::LogicalSize::new(width, height));
            Ok(json!({}))
        }
        Request::Screenshot => {
            let pixels = window.window().take_snapshot()?;
            Ok(json!({
                "width": pixels.width(),
                "height": pixels.height(),
                "rgba": base64::engine::general_purpose::STANDARD.encode(pixels.as_bytes()),
            }))
        }
    }
}

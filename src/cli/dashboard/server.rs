//! Serves the page to this computer only.
//!
//! The holdings files are private to their owner, so the page is too: the address carries a key,
//! other websites are refused, and nothing here can change anything.

use super::backtests::Opened;
use super::list::Listed;
use super::screens::ScreenAsk;
use super::share::Asked;
use super::{
    App, backtests_page, list_page, page, screens_page, share_page, strategies, strategies_page,
};
use crate::cli::error::bail_invalid;
use anyhow::{Context, Result};
use axum::Router;
use axum::extract::Request;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;
use stockwise_types::private_fs;
use tokio::net::TcpListener;

const CSS: &str = include_str!("app.css");
const JS: &str = include_str!("app.js");
const POLICY: &str = "default-src 'none'; style-src 'self'; script-src 'self'; \
     connect-src 'self'; img-src 'self'; base-uri 'none'; form-action 'none'; \
     frame-ancestors 'none'";
const KEY_BYTES: usize = 32;

/// A key for this run only. A tab left open keeps asking with the old key after StockWise stops,
/// and another user's program could then take the port and read it: by then it opens nothing.
pub(super) fn new_key() -> Result<String> {
    let mut bytes = [0_u8; KEY_BYTES];
    getrandom::fill(&mut bytes)
        .map_err(|err| anyhow::anyhow!("no random numbers from the system: {err}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub(super) async fn listen(port: u16) -> Result<TcpListener> {
    match TcpListener::bind(("127.0.0.1", port)).await {
        Ok(listener) => Ok(listener),
        Err(err) if err.kind() == ErrorKind::AddrInUse => {
            bail_invalid!(
                "port {port} is in use, perhaps by another dashboard; choose one with `--port`"
            )
        }
        Err(err) => Err(err).with_context(|| format!("failed to listen on 127.0.0.1:{port}")),
    }
}

/// Opens the page through a private file, because other users can see the arguments of programs.
pub(super) fn open_browser(door: &Path, url: &str) -> Result<()> {
    start(prepare_browser(door, url)?)
}

/// Opens a saved page.
pub(in crate::cli) fn open_file(page: &Path) -> Result<()> {
    start(opener(page))
}

fn start(mut command: std::process::Command) -> Result<()> {
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command.spawn()?;
    Ok(())
}

/// Writes the file that forwards to `url`, and returns the command that opens the file.
pub(super) fn prepare_browser(door: &Path, url: &str) -> Result<std::process::Command> {
    if let Some(folder) = door.parent() {
        private_fs::create_dir_all(folder)
            .with_context(|| format!("failed to create {}", folder.display()))?;
    }
    let html = format!(
        "<!DOCTYPE html><meta charset=\"utf-8\"><meta name=\"referrer\" content=\"no-referrer\">\
         <meta http-equiv=\"refresh\" content=\"0;url={url}\"><title>StockWise</title>"
    );
    private_fs::write(door, html.as_bytes())
        .with_context(|| format!("failed to write {}", door.display()))?;
    Ok(opener(door))
}

fn opener(file: &Path) -> std::process::Command {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    let mut command = std::process::Command::new(program);
    command.arg(file);
    command
}

pub(super) async fn serve(
    listener: TcpListener,
    app: Arc<App>,
    key: String,
    port: u16,
) -> Result<()> {
    axum::serve(listener, router(app, key, port))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .context("the dashboard server stopped with an error")
}

pub(super) fn router(app: Arc<App>, key: String, port: u16) -> Router {
    Router::new().fallback(move |request: Request| {
        let (app, key) = (Arc::clone(&app), key.clone());
        let head = request.into_parts().0;
        async move { protect(answer(&app, &key, port, &head).await) }
    })
}

async fn answer(app: &Arc<App>, key: &str, port: u16, request: &Parts) -> Response {
    if request.method != Method::GET {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let headers = &request.headers;
    if !names_this_computer(headers, port) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(rest) = after_key(request.uri.path(), key) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let welcome = from_the_page_itself(headers) || (rest == "/" && opens_a_tab(headers));
    if !welcome {
        return StatusCode::FORBIDDEN.into_response();
    }
    let typed =
        |kind: &'static str, body: String| ([(header::CONTENT_TYPE, kind)], body).into_response();
    let html = |body: String| typed("text/html; charset=utf-8", body);
    let nothing = || StatusCode::NOT_FOUND.into_response();
    // Only these pages are asked something. It is read into numbers and known words here.
    let query = request.uri.query();
    let (mut asked, mut listed, mut screen_ask) =
        (Asked::default(), Listed::default(), ScreenAsk::default());
    let (mut strategy, mut opened) = (None, Opened::default());
    let understood = match rest {
        "/share" | "/content/share" => query
            .and_then(Asked::parse)
            .map(|read| asked = read)
            .is_some(),
        "/holdings" | "/content/holdings" => {
            query.is_none_or(|query| Listed::parse(query).map(|read| listed = read).is_some())
        }
        "/screens" | "/content/screens" => query.is_none_or(|query| {
            ScreenAsk::parse(query)
                .map(|read| screen_ask = read)
                .is_some()
        }),
        "/paper" | "/content/paper" => {
            strategy = query.and_then(strategies::parse);
            query.is_none() || strategy.is_some()
        }
        "/backtests" | "/content/backtests" => {
            query.is_none_or(|query| Opened::parse(query).map(|read| opened = read).is_some())
        }
        _ => query.is_none(),
    };
    if !understood {
        return nothing();
    }
    match rest {
        "/" => html(page::page(&Arc::clone(app).at_once().await)),
        "/content" => html(page::content(&app.current().await)),
        "/holdings" | "/content/holdings" => {
            let whole = rest == "/holdings";
            let view = if whole {
                Arc::clone(app).at_once().await
            } else {
                app.current().await
            };
            let list = list_page::holdings(&view, listed, &app.earned().await);
            if whole {
                let from = format!("content/{}", listed.address());
                html(page::shell(page::Place::Holdings, &from, &view, &list))
            } else {
                html(list)
            }
        }
        "/screens" | "/content/screens" => {
            let whole = rest == "/screens";
            let view = if whole {
                Arc::clone(app).at_once().await
            } else {
                app.current().await
            };
            let saved = app.saved_screens().await;
            let body = screens_page::screens(&view, &saved, screen_ask);
            if whole {
                let from = format!("content/{}", screen_ask.address());
                html(page::shell(page::Place::Screens, &from, &view, &body))
            } else {
                html(body)
            }
        }
        "/share" | "/content/share" => {
            let whole = rest == "/share";
            let view = if whole {
                Arc::clone(app).at_once().await
            } else {
                app.current().await
            };
            let share = match app.story(asked, &view).await {
                Some(story) => share_page::share(&view, &story),
                // Sold or taken out of the settings while its page was open.
                None if app.knows(asked.number) => share_page::gone(&view),
                None => return nothing(),
            };
            if whole {
                let from = format!("content/{}", asked.address());
                html(page::shell(page::Place::Share, &from, &view, &share))
            } else {
                html(share)
            }
        }
        "/paper" | "/content/paper" => {
            let whole = rest == "/paper";
            let view = if whole {
                Arc::clone(app).at_once().await
            } else {
                app.current().await
            };
            let desk = app.desk().await;
            let (studied, older) = app.studied(&desk).await;
            let seen = strategies_page::Seen {
                view: &view,
                desk: &desk,
                studied: &studied,
                older: older.as_deref(),
                today: app.today(),
            };
            let all = desk
                .as_ref()
                .as_ref()
                .map_or(&[][..], |desk| &desk.strategies);
            let (place, from, content) = match strategy {
                None => (
                    page::Place::Paper,
                    "content/paper".into(),
                    strategies_page::list(&seen),
                ),
                Some(number) => {
                    let content = match all.iter().find(|kept| kept.number == number) {
                        Some(kept) => strategies_page::one(&seen, kept),
                        None if app.knows_strategy(number) => strategies_page::gone(&view),
                        None => return nothing(),
                    };
                    (
                        page::Place::Strategy,
                        format!("content/paper?n={number}"),
                        content,
                    )
                }
            };
            if whole {
                html(page::shell(place, &from, &view, &content))
            } else {
                html(content)
            }
        }
        "/backtests" | "/content/backtests" => {
            let whole = rest == "/backtests";
            let view = if whole {
                Arc::clone(app).at_once().await
            } else {
                app.current().await
            };
            let (shelf, known) = app.saved_tests(opened).await;
            let asked = [opened.first, opened.second];
            let asked = asked.iter().flatten().count();
            let lost = shelf.as_ref().is_ok_and(|shelf| shelf.open.len() < asked);
            let content = match (lost, known) {
                (false, _) => {
                    let is_on = app.saves_tests().await;
                    backtests_page::backtests(&view, &shelf, opened, is_on)
                }
                (true, true) => backtests_page::gone(&view),
                (true, false) => return nothing(),
            };
            if whole {
                let from = format!("content/{}", opened.address());
                html(page::shell(page::Place::Backtests, &from, &view, &content))
            } else {
                html(content)
            }
        }
        "/app.css" => typed("text/css; charset=utf-8", CSS.into()),
        "/app.js" => typed("text/javascript; charset=utf-8", JS.into()),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

/// A website can point its own name at 127.0.0.1, but the browser still sends that name.
fn names_this_computer(headers: &HeaderMap, port: u16) -> bool {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    host.is_some_and(|host| {
        ["127.0.0.1", "localhost"].iter().any(|name| {
            // Browsers leave out the usual port of a website.
            host == format!("{name}:{port}") || (port == 80 && host == *name)
        })
    })
}

/// What follows `/k/<key>`. Every byte is compared, so the time taken says nothing about the key.
fn after_key<'a>(path: &'a str, key: &str) -> Option<&'a str> {
    let path = path.strip_prefix("/k/")?;
    let (given, rest) = path.split_at_checked(key.len())?;
    let differs = given
        .bytes()
        .zip(key.bytes())
        .fold(0, |d, (a, b)| d | (a ^ b));
    (differs == 0).then_some(rest)
}

fn sent(headers: &HeaderMap, name: &str) -> Option<String> {
    Some(headers.get(name)?.to_str().ok()?.to_ascii_lowercase())
}

/// Browsers say where a request comes from. Tools such as `curl` do not, and need the key anyway.
fn from_the_page_itself(headers: &HeaderMap) -> bool {
    sent(headers, "sec-fetch-site").is_none_or(|site| site == "same-origin" || site == "none")
}

fn opens_a_tab(headers: &HeaderMap) -> bool {
    sent(headers, "sec-fetch-mode").as_deref() == Some("navigate")
        && sent(headers, "sec-fetch-dest").as_deref() == Some("document")
}

fn protect(mut response: Response) -> Response {
    let headers = response.headers_mut();
    for (name, value) in [
        ("content-security-policy", POLICY),
        ("cache-control", "no-store"),
        ("referrer-policy", "no-referrer"),
        ("x-content-type-options", "nosniff"),
        ("cross-origin-resource-policy", "same-origin"),
        ("cross-origin-opener-policy", "same-origin"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

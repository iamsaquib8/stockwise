//! When a session over HTTP ends. `rmcp` keeps one as long as the app has a stream open, also when that
//! app hangs, and its subscriptions would keep a price feed going for ever.

use axum::extract::{Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use rmcp::model::{PingRequest, ServerRequest};
use rmcp::service::{Peer, PeerRequestOptions, RoleServer};
use rmcp::transport::streamable_http_server::session::SessionManager;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const HEADER: &str = "mcp-session-id";

/// This many unanswered pings in a row, and a silent app counts as gone.
const MISSED_PINGS: u32 = 3;

/// All sessions of the HTTP server.
pub(crate) struct HttpSessions {
    pub(crate) all: Arc<LocalSessionManager>,
    /// The time without traffic after which a session ends.
    idle: Duration,
    /// When each session last sent something. Older ones than `idle` are left out.
    heard: Mutex<HashMap<String, Instant>>,
}

impl HttpSessions {
    pub(crate) fn new(idle: Duration) -> Arc<Self> {
        let mut all = LocalSessionManager::default();
        all.session_config.keep_alive = Some(idle);
        Arc::new(Self {
            all: Arc::new(all),
            idle,
            heard: Mutex::default(),
        })
    }

    fn heard(&self) -> MutexGuard<'_, HashMap<String, Instant>> {
        let mut heard = self.heard.lock().unwrap_or_else(PoisonError::into_inner);
        heard.retain(|_, at| at.elapsed() < self.idle);
        heard
    }

    /// Notes every message of an app, whatever it asks for.
    pub(crate) async fn listen(
        State(sessions): State<Arc<Self>>,
        request: Request,
        next: Next,
    ) -> Response {
        let id = request
            .headers()
            .get(HEADER)
            .and_then(|id| id.to_str().ok());
        if let Some(id) = id.filter(|_| request.method() == Method::POST) {
            sessions.heard().insert(id.into(), Instant::now());
        }
        next.run(request).await
    }

    /// Ping the app so that its quiet session does not end. When it leaves
    /// [`MISSED_PINGS`] unanswered, has sent nothing for the idle time and waits for no answer, nobody
    /// may be there any more, and its session ends.
    pub(crate) async fn watch(
        self: Arc<Self>,
        id: String,
        peer: Peer<RoleServer>,
        calls: Arc<Calls>,
    ) {
        let pause = self.idle / 3;
        let quiet = || calls.quiet_for(self.idle) && !self.heard().contains_key(&id);
        let mut missed = 0;
        while missed < MISSED_PINGS || !quiet() {
            tokio::time::sleep(pause).await;
            let ping = ServerRequest::PingRequest(PingRequest::default());
            let options = PeerRequestOptions::with_timeout(pause);
            let answered = match peer.send_request_with_option(ping, options).await {
                Ok(asked) => asked.await_response().await.is_ok(),
                Err(_) => false,
            };
            missed = if answered { 0 } else { missed + 1 };
        }
        let _ = self.all.close_session(&id.as_str().into()).await;
    }
}

/// The session that the request `parts` belongs to.
pub(crate) fn session_id(parts: Option<&axum::http::request::Parts>) -> Option<String> {
    let id = parts?.headers.get(HEADER)?.to_str().ok()?;
    Some(id.to_string())
}

/// The tool calls of one app: how many run, and when the last one ended.
#[derive(Default)]
pub(crate) struct Calls(Mutex<(usize, Option<Instant>)>);

impl Calls {
    fn state(&self) -> MutexGuard<'_, (usize, Option<Instant>)> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One more runs, until the answer is dropped.
    pub(crate) fn begin(self: &Arc<Self>) -> Running {
        self.state().0 += 1;
        Running(Arc::clone(self))
    }

    fn quiet_for(&self, time: Duration) -> bool {
        let (running, ended) = *self.state();
        running == 0 && ended.is_none_or(|at| at.elapsed() >= time)
    }
}

pub(crate) struct Running(Arc<Calls>);

impl Drop for Running {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.0 -= 1;
        state.1 = Some(Instant::now());
    }
}

//! The desktop app's requests to the team directory ([`Services::http`]): each one on a thread of
//! its own with `ureq`, its answer handed back through a future that wakes the window when it
//! arrives. The directory is the gateway beside the server in Preferences (`<server>/board/…`);
//! the personal server address in the URL says who asks, so no cookie or key is sent.
//!
//! [`Services::http`]: figcraft_ui_egui::Services::http

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use figcraft_ui_egui::{HttpFuture, HttpReply, HttpRequest};

/// The most bytes read from an answer (a preview picture is far smaller).
const MAX_BODY: u64 = 32 << 20;

/// How long a request may take in all.
const TIMEOUT: Duration = Duration::from_secs(40);

/// Where the request's thread leaves its answer, and the waker to call then.
#[derive(Default)]
struct Slot {
    reply: Option<Result<HttpReply, String>>,
    waker: Option<Waker>,
}

struct Pending(Arc<Mutex<Slot>>);

impl Future for Pending {
    type Output = Result<HttpReply, String>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match slot.reply.take() {
            Some(reply) => Poll::Ready(reply),
            None => {
                slot.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

/// Send `req` on a thread of its own.
pub fn request(req: HttpRequest) -> HttpFuture {
    let slot = Arc::new(Mutex::new(Slot::default()));
    let back = Arc::clone(&slot);
    let started = std::thread::Builder::new().name("figcraft-team-http".into()).spawn(move || {
        let reply = send(&req);
        let waker = {
            let mut slot = back.lock().unwrap_or_else(PoisonError::into_inner);
            slot.reply = Some(reply);
            slot.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    });
    match started {
        Ok(_) => Box::pin(Pending(slot)),
        Err(e) => Box::pin(std::future::ready(Err(format!("couldn't start the request: {e}")))),
    }
}

fn send(req: &HttpRequest) -> Result<HttpReply, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(TIMEOUT)).build().into();
    let response = if req.method == "POST" {
        agent.post(&req.url).header("Content-Type", "application/json").header("X-Board", "1").send(req.body.as_deref().unwrap_or("{}"))
    } else {
        agent.get(&req.url).header("X-Board", "1").call()
    }
    .map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    let body = response.into_body().with_config().limit(MAX_BODY).read_to_vec().map_err(|e| e.to_string())?;
    Ok(HttpReply { status, body })
}

//! Read-only `/health` and `/metrics` endpoints served over plain HTTP
//! on the local network. `/health` returns the live persist-region
//! snapshot as JSON so the same data exposed by the bin's
//! `dump-persist` debug-port tool is accessible from any device on the
//! LAN with `curl`. `/metrics` renders the same snapshot in the
//! Prometheus text format for a scraper (see `docs/monitoring.md`).
//!
//! Architecture notes:
//!
//! * Runs in its own embassy task so a stalled client can't delay
//!   `watchdog_feeder_task`. picoserve handles request framing,
//!   bounded buffers, and read/write timeouts internally; the watchdog
//!   isolation is *ours* to enforce by giving it a dedicated task.
//! * Pool size = 1 — one in-flight connection at a time. This is a
//!   debug endpoint, not a multi-tenant API. Concurrent clients queue
//!   at the TCP accept layer.
//! * Plain HTTP, no auth. Same threat model as the rest of the
//!   firmware: it sits on the local network behind the user's wifi.
//! * **No drift surface.** The response body *is* `persist::Snapshot`,
//!   serialized via its derived `Serialize` impl (see
//!   `pico-core::persist_data`). Adding a field to `Snapshot`
//!   automatically appears in `/health` — there is no parallel
//!   response struct that can fall behind. The host-side round-trip
//!   test in `persist_data::tests` locks in the JSON shape.
//! * No alloc on this path, so `/health` keeps working under heap
//!   pressure (which is exactly when it's most useful for debugging).
//!   Both bodies are rendered into one static buffer, [`BODY`], whose
//!   worst-case contents are asserted by host tests: `/health` via
//!   `serde-json-core`, `/metrics` via `pico_core::metrics::render`
//!   (which never emits sample timestamps; there is no wall clock).
//! * **Response futures stay small.** A handler that returns its body
//!   by value puts it in its future, and rustc copies that future
//!   through the stack at each layer of picoserve's routing. With
//!   picoserve 0.19 that came to a 55 KB stack frame per request,
//!   which overflowed the Sharp build's stack into the persist region
//!   and wedged it until the watchdog fired. Returning a guard on
//!   [`BODY`] keeps the body out of the future. `pico_stack_free_min_bytes`
//!   on `/metrics` shows how much headroom is left.

#![allow(clippy::needless_pass_by_value)]

use anova_oven_pico_core::persist_data::HEALTH_JSON_MAX_LEN;
use embassy_executor::Spawner;
use embassy_net::Stack;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::{Mutex, MutexGuard};
use picoserve::{
    io::Write,
    make_static,
    response::{Content, IntoResponse},
    routing::get,
    AppBuilder, AppRouter,
};

use crate::persist;

const PORT: u16 = 80;

/// One connection at a time. The endpoints are for interactive debug
/// use (one `curl` from a laptop) plus one scraper every ~30 s, not a
/// fan-out API; serializing keeps memory predictable. A scrape that
/// overlaps a `curl` queues at the TCP accept layer.
const WEB_TASK_POOL_SIZE: usize = 1;

const TCP_RX_BUF_LEN: usize = 1024;
const TCP_TX_BUF_LEN: usize = 1024;
/// picoserve's internal buffer for parsing the request line + headers.
/// A typical browser GET fits well inside 2 KiB.
const HTTP_BUF_LEN: usize = 2048;

struct AppProps;

impl AppBuilder for AppProps {
    type PathRouter = impl picoserve::routing::PathRouter;

    fn build_app(self) -> picoserve::Router<Self::PathRouter> {
        picoserve::Router::new()
            .route("/health", get(health_handler))
            .route("/metrics", get(metrics_handler))
    }
}

/// `Connection: close` after each response — we never reuse sockets,
/// so keep-alive would just hold resources for nothing. picoserve's
/// default timeouts (5s start / 3s read / 1s write) bound how long a
/// slow or hung client can keep the task busy, which is what protects
/// the watchdog feeder from being indirectly starved.
static CONFIG: picoserve::Config =
    picoserve::Config::const_default().close_connection_after_response();

/// Room for the larger of the two bodies. Both worst cases are asserted
/// by host tests in `pico-core`.
const BODY_BUF_LEN: usize = if HEALTH_JSON_MAX_LEN > anova_oven_pico_core::metrics::METRICS_BUF_LEN
{
    HEALTH_JSON_MAX_LEN
} else {
    anova_oven_pico_core::metrics::METRICS_BUF_LEN
};

struct BodyBuf {
    bytes: [u8; BODY_BUF_LEN],
    len: usize,
}

/// The one response body. With one connection at a time the lock is
/// never contended; it is there to make the sharing sound.
static BODY: Mutex<CriticalSectionRawMutex, BodyBuf> = Mutex::new(BodyBuf {
    bytes: [0; BODY_BUF_LEN],
    len: 0,
});

async fn health_handler() -> impl IntoResponse {
    let mut body = BODY.lock().await;
    // Only fails if the snapshot outgrows HEALTH_JSON_MAX_LEN, which the
    // host test rules out; an empty body is the visible symptom if not.
    body.len = serde_json_core::to_slice(&persist::read_live(), &mut body.bytes).unwrap_or(0);
    Body {
        guard: body,
        content_type: "application/json",
    }
}

async fn metrics_handler() -> impl IntoResponse {
    let mut body = BODY.lock().await;
    let rendered = anova_oven_pico_core::metrics::render(&persist::read_live());
    let len = rendered.len();
    body.bytes[..len].copy_from_slice(rendered.as_bytes());
    body.len = len;
    Body {
        guard: body,
        content_type: anova_oven_pico_core::metrics::CONTENT_TYPE,
    }
}

/// A rendered body, held by its lock on [`BODY`] until it is written.
struct Body {
    guard: MutexGuard<'static, CriticalSectionRawMutex, BodyBuf>,
    content_type: &'static str,
}

impl Content for Body {
    fn content_type(&self) -> &'static str {
        self.content_type
    }

    fn content_length(&self) -> usize {
        self.guard.len
    }

    async fn write_content<W: Write>(self, writer: W) -> Result<(), W::Error> {
        self.guard.bytes[..self.guard.len]
            .write_content(writer)
            .await
    }
}

#[embassy_executor::task(pool_size = WEB_TASK_POOL_SIZE)]
async fn web_task(task_id: usize, stack: Stack<'static>, app: &'static AppRouter<AppProps>) -> ! {
    let mut tcp_rx_buffer = [0u8; TCP_RX_BUF_LEN];
    let mut tcp_tx_buffer = [0u8; TCP_TX_BUF_LEN];
    let mut http_buffer = [0u8; HTTP_BUF_LEN];

    picoserve::Server::new(app, &CONFIG, &mut http_buffer)
        .listen_and_serve(task_id, stack, PORT, &mut tcp_rx_buffer, &mut tcp_tx_buffer)
        .await
        .into_never()
}

/// Spawn the `/health` server. Call once after the embassy-net stack
/// has a DHCP lease.
pub fn spawn(spawner: Spawner, stack: Stack<'static>) {
    let app = make_static!(AppRouter<AppProps>, AppProps.build_app());
    for task_id in 0..WEB_TASK_POOL_SIZE {
        spawner.spawn(web_task(task_id, stack, app).unwrap());
    }
}

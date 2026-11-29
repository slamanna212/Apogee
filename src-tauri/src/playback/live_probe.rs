//! Live soak harness: plays a real station through the full engine and prints every
//! engine event and log line with a timestamp. Ignored by default; run with
//!   APOGEE_PROBE_URL=http://host/live/user/pass/1120.ts APOGEE_PROBE_SECS=120 \
//!   cargo test --lib live_probe -- --ignored --nocapture
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use super::device::DeviceRequest;
use super::engine::{start_session, AudioSettings, EngineEvent, EventSink};
use crate::network::{redact_text, NetworkService};
use apogee_playback_core::session::Generation;

static T0: OnceLock<Instant> = OnceLock::new();
fn ts() -> f64 {
    T0.get_or_init(Instant::now).elapsed().as_secs_f64()
}

struct Logger;
impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.target().starts_with("apogee") && m.level() <= log::Level::Debug
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            eprintln!(
                "[{:7.2}] {:5} {}",
                ts(),
                r.level(),
                redact_text(&r.args().to_string())
            );
        }
    }
    fn flush(&self) {}
}

struct Sink;
impl EventSink for Sink {
    fn emit(&self, event: EngineEvent) {
        if !matches!(event, EngineEvent::Spectrum { .. }) {
            eprintln!("[{:7.2}] EVENT {event:?}", ts());
        }
    }
}

#[tokio::test]
#[ignore = "needs a live stream: set APOGEE_PROBE_URL"]
async fn live_probe() {
    let _ = log::set_logger(&Logger).map(|()| log::set_max_level(log::LevelFilter::Debug));
    let url = std::env::var("APOGEE_PROBE_URL").expect("APOGEE_PROBE_URL");
    let secs: u64 = std::env::var("APOGEE_PROBE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);
    let settings = AudioSettings {
        muted: std::env::var("APOGEE_PROBE_AUDIBLE").is_err(),
        ..AudioSettings::default()
    };
    ts();
    let session = start_session(
        Generation::default(),
        url,
        &DeviceRequest::SystemDefault,
        settings,
        NetworkService::new().expect("network"),
        Arc::new(Sink),
    )
    .expect("start session");
    eprintln!(
        "[{:7.2}] session started on {:?} {:?}",
        ts(),
        session.device_name(),
        session.output_format()
    );
    tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
    drop(session);
    eprintln!("[{:7.2}] done", ts());
}

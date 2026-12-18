//! Prometheus text exposition. Keep label cardinality bounded by the trusted
//! node registry. Participant IDs, room numbers and credentials stay out.
use super::{MONITOR, Ordering};
use crate::rooms::Rooms;
use axum::{extract::State, http::header};
use std::fmt::Write;

fn label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

pub(super) async fn scrape(State(rooms): State<Rooms>) -> impl axum::response::IntoResponse {
    let mut body = String::new();
    let (members, mirrored) = rooms.local_usage();
    for (name, description, value) in [
        ("members", "Live local media endpoints", members),
        (
            "mirrored_members",
            "Local endpoints with a ready standby",
            mirrored,
        ),
    ] {
        writeln!(body,"# HELP rtp_gateway_{name} {description}\n# TYPE rtp_gateway_{name} gauge\nrtp_gateway_{name} {value}").unwrap();
    }
    if let Some(m) = MONITOR.get() {
        let dropped = m.dropped.load(Ordering::Relaxed);
        writeln!(body,"# HELP rtp_gateway_dropped_events_total Telemetry events discarded on this gateway\n# TYPE rtp_gateway_dropped_events_total counter\nrtp_gateway_dropped_events_total {dropped}").unwrap();
    }
    let inventory = rooms.engine.inventory().await;
    for (name, description, key) in [
        (
            "up",
            "Successful authenticated media capacity probe",
            "healthy",
        ),
        (
            "draining",
            "Node excluded from new room placement",
            "draining",
        ),
        (
            "occupied",
            "Occupied media seats including standby copies",
            "used",
        ),
        ("capacity", "Maximum concurrent media seats", "capacity"),
    ] {
        writeln!(
            body,
            "# HELP rtp_media_{name} {description}\n# TYPE rtp_media_{name} gauge"
        )
        .unwrap();
        for node in &inventory {
            let address = label(node["address"].as_str().unwrap_or_default());
            let region = label(node["region"].as_str().unwrap_or_default());
            // Unreachable capacity is unknown. Publishing zero would make a
            // failed node look like an idle destination for a scaling rule.
            let Some(value) = node[key]
                .as_u64()
                .or_else(|| node[key].as_bool().map(u64::from))
            else {
                continue;
            };
            writeln!(
                body,
                "rtp_media_{name}{{address=\"{address}\",region=\"{region}\"}} {value}"
            )
            .unwrap();
        }
    }
    (
        [
            (
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn labels_cannot_inject_a_second_sample() {
        assert_eq!(label("east\\test\"\nnext"), "east\\\\test\\\"\\nnext");
    }
}

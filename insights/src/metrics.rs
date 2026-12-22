//! OpenTelemetry metrics for the insights query tools (TECH-2026-050 §9).
//!
//! Same stack as tiering (`nasiko_event_store::metrics`): `global::meter`, exported by the
//! server's OTLP meter provider, scraped by Prometheus from the collector, where the names below
//! read `nasiko_insights_call_duration_seconds`, `nasiko_insights_rejected_total` and
//! `nasiko_insights_lance_rows_scanned`. With no provider installed (tests) they record nothing.
//! Labels are bounded: a tool name, an error code, and the datasets one query reads.

use std::sync::OnceLock;
use std::time::Duration;

use opentelemetry::KeyValue;
use opentelemetry::global;
use opentelemetry::metrics::{Counter, Histogram};

use crate::result::QueryError;

pub struct InsightsMetrics {
    call_seconds: Histogram<f64>,
    rejected: Counter<u64>,
    lance_rows_scanned: Histogram<u64>,
}

pub fn metrics() -> &'static InsightsMetrics {
    static M: OnceLock<InsightsMetrics> = OnceLock::new();
    M.get_or_init(|| {
        let meter = global::meter("nasiko.insights");
        InsightsMetrics {
            call_seconds: meter
                .f64_histogram("nasiko.insights.call.duration")
                .with_unit("s")
                .with_description("Duration of one insights query call, by tool and outcome")
                .build(),
            rejected: meter
                .u64_counter("nasiko.insights.rejected")
                .with_description("Insights query calls that returned an error, by tool and code")
                .build(),
            lance_rows_scanned: meter
                .u64_histogram("nasiko.insights.lance.rows_scanned")
                .with_description(
                    "Rows one insights_lance_query call read, by the datasets it read",
                )
                .build(),
        }
    })
}

impl InsightsMetrics {
    /// One finished call of `tool`: its duration, labelled `ok` or with its error code, and the
    /// error counted.
    pub fn call<T>(&self, tool: &'static str, took: Duration, result: &Result<T, QueryError>) {
        let outcome = match result {
            Ok(_) => "ok".to_owned(),
            Err(e) => e.code.clone(),
        };
        if result.is_err() {
            self.rejected.add(
                1,
                &[
                    KeyValue::new("tool", tool),
                    KeyValue::new("reason", outcome.clone()),
                ],
            );
        }
        self.call_seconds.record(
            took.as_secs_f64(),
            &[
                KeyValue::new("tool", tool),
                KeyValue::new("outcome", outcome),
            ],
        );
    }

    /// The rows one Lance query read; `datasets` names what it read, joined by `+`.
    pub fn lance_scanned(&self, datasets: String, rows: u64) {
        self.lance_rows_scanned
            .record(rows, &[KeyValue::new("datasets", datasets)]);
    }
}

// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The aggregation of metrics.

mod core;
pub mod options;
pub mod service;

pub use self::core::*;
/// The sketches payload type in `FlushResponse`.
pub use datadog_protos::metrics::SketchPayload;
pub use options::{AggregatorOptions, FixedOrigins, HistogramConfig};
pub use service::{AggregatorHandle, AggregatorService, FlushResponse};

// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! OTLP logs gRPC server and mapping.
//!
//! This module receives OTLP log records over gRPC and maps them to Datadog intake entries.

mod mapping;
mod server;

pub use mapping::{BaseFields, translate};
pub use server::OtlpLogsServer;

/// Helpers that build OTLP requests in tests.
#[cfg(test)]
mod test_util {
    use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
    use opentelemetry_proto::tonic::common::v1::{
        AnyValue, InstrumentationScope, KeyValue, KeyValueList, any_value,
    };
    use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
    use opentelemetry_proto::tonic::resource::v1::Resource;

    pub(crate) const NOW_MS: i64 = 42;

    pub(crate) fn str_attr(key: &str, value: &str) -> KeyValue {
        attr(key, any_value::Value::StringValue(value.into()))
    }

    pub(crate) fn int_attr(key: &str, value: i64) -> KeyValue {
        attr(key, any_value::Value::IntValue(value))
    }

    pub(crate) fn double_attr(key: &str, value: f64) -> KeyValue {
        attr(key, any_value::Value::DoubleValue(value))
    }

    pub(crate) fn attr(key: &str, value: any_value::Value) -> KeyValue {
        KeyValue {
            key: key.into(),
            value: Some(AnyValue { value: Some(value) }),
            ..Default::default()
        }
    }

    pub(crate) fn map_attr(key: &str, values: Vec<KeyValue>) -> KeyValue {
        attr(key, any_value::Value::KvlistValue(KeyValueList { values }))
    }

    pub(crate) fn named_scope(name: &str) -> InstrumentationScope {
        InstrumentationScope {
            name: name.into(),
            ..Default::default()
        }
    }

    pub(crate) fn body(text: &str) -> Option<AnyValue> {
        Some(AnyValue {
            value: Some(any_value::Value::StringValue(text.into())),
        })
    }

    pub(crate) fn request(
        resource: Vec<KeyValue>,
        scope: InstrumentationScope,
        record: LogRecord,
    ) -> ExportLogsServiceRequest {
        ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: Some(Resource {
                    attributes: resource,
                    ..Default::default()
                }),
                scope_logs: vec![ScopeLogs {
                    scope: Some(scope),
                    log_records: vec![record],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
    }
}

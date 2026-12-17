// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Startup settings read once from the environment.

/// The API key from `DD_API_KEY`, trimmed; `None` when unset, empty or only whitespace.
pub fn api_key(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_key_decision() {
        let cases = [
            (None, None),
            (Some(""), None),
            (Some("   "), None),
            (Some("\t\n"), None),
            (Some("abc"), Some("abc")),
            (Some(" abc\n"), Some("abc")),
        ];
        for (raw, want) in cases {
            assert_eq!(api_key(raw).as_deref(), want, "{raw:?}");
        }
    }
}

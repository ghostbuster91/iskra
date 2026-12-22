//! RFC 8259 JSON validation (`serde_json`) and pane capability identifier checks.
//!
//! Shared by `iskra-server` (to reject malformed JSON payloads at the daemon boundary without
//! panicking) and `iskra-cli` (for early client-side checks).

/// Maximum byte length of a pane state key or RPC method name.
pub const MAX_CAP_NAME_LEN: usize = 64;

/// Maximum byte length of an RPC method description.
pub const MAX_METHOD_DESC_BYTES: usize = 256;

/// Maximum byte length of an RPC method's optional `params_schema` JSON.
pub const MAX_METHOD_SCHEMA_BYTES: usize = 4 * 1024;

/// Maximum byte length of one pane state JSON value.
pub const MAX_PANE_STATE_VALUE_BYTES: usize = 64 * 1024;

/// Maximum total bytes of keys + JSON values stored in one pane's state map.
pub const MAX_PANE_STATE_TOTAL_BYTES: usize = 256 * 1024;

/// Maximum number of state keys stored on one pane.
pub const MAX_PANE_STATE_KEYS: usize = 64;

/// Maximum byte length of an RPC call's `params_json` or `result_json`.
pub const MAX_RPC_PAYLOAD_BYTES: usize = 256 * 1024;

/// Maximum byte length of an RPC error code.
pub const MAX_RPC_ERROR_CODE_BYTES: usize = 64;

/// Maximum byte length of an RPC error message.
pub const MAX_RPC_ERROR_MESSAGE_BYTES: usize = 4 * 1024;

/// Maximum registered RPC methods on one pane.
pub const MAX_PANE_METHODS: usize = 64;

/// Maximum registered RPC methods owned by one client connection across all panes.
pub const MAX_CLIENT_METHODS: usize = 256;

/// Whether `name` is a valid pane state key or RPC method name:
/// 1..=64 ASCII bytes from `[A-Za-z0-9._:/-]`, not starting with `-`, and not `.` or `..`.
pub fn is_valid_cap_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_CAP_NAME_LEN
        && !name.starts_with('-')
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
}

/// Validate a pane state key or RPC method name with a human-readable error.
pub fn validate_cap_name(kind: &str, name: &str) -> Result<(), String> {
    if is_valid_cap_name(name) {
        Ok(())
    } else {
        Err(format!(
            "invalid {kind} `{}` (expected 1..={MAX_CAP_NAME_LEN} chars of [A-Za-z0-9._:/-], not starting with `-`)",
            crate::truncate_for_error(name, 64)
        ))
    }
}

/// Validate that `input` is a single RFC 8259 JSON value (with `serde_json`'s recursion limit
/// and strict UTF-16 surrogate checks).
pub fn validate(input: &str) -> Result<(), String> {
    serde_json::from_str::<serde_json::Value>(input)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Trim surrounding JSON whitespace and validate `input`, returning the trimmed JSON slice.
pub fn validate_trimmed(input: &str) -> Result<&str, String> {
    let trimmed = input.trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r'));
    validate(trimmed)?;
    Ok(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_valid_and_invalid_json() {
        for good in [
            "null",
            "true",
            "false",
            "0",
            "-42.5e+2",
            "\"hello\\n\\u0041\\ud83d\\ude00\"",
            "{}",
            "[]",
            " { \"selected_file\" : \"/src/main.rs\" , \"lines\" : [1, 2, 3] } ",
        ] {
            assert!(validate(good).is_ok(), "should accept {good:?}");
        }

        for bad in [
            "",
            "   ",
            "01",
            "1.",
            "-",
            "1e",
            "[1,]",
            "{\"a\":1,}",
            "{a:1}",
            "\"a\nb\"",
            "\"\\ud83d\"",
            "\"\\ude00\"",
            "\"\\x\"",
            "true false",
            "undefined",
        ] {
            assert!(validate(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn enforces_json_depth_limit() {
        // `serde_json`'s default recursion limit is 128.
        let too_deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
        assert!(validate(&too_deep).is_err());
    }

    #[test]
    fn validates_cap_names() {
        for good in [
            "open",
            "selected_file",
            "current_buffer",
            "git.branch",
            "nav/reveal",
            "nvim:buffer-1",
        ] {
            assert!(is_valid_cap_name(good), "{good:?}");
        }
        for bad in [
            "",
            ".",
            "..",
            "-open",
            "has space",
            "has;semi",
            "bad\nname",
            &"a".repeat(MAX_CAP_NAME_LEN + 1),
        ] {
            assert!(!is_valid_cap_name(bad), "{bad:?}");
        }
    }
}

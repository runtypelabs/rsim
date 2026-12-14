//! Lenient reads from untyped provider JSON, where a missing or mistyped field reads as absent.

use serde_json::{Map, Value};

/// `path` is an object key, or a JSON pointer when it starts with `/`.
pub(crate) trait JsonExt {
    fn at(&self, path: &str) -> Option<&Value>;

    fn text(&self, path: &str) -> Option<&str> {
        self.at(path)?.as_str()
    }

    /// Empty when the field is absent or not an array.
    fn list(&self, path: &str) -> &[Value] {
        self.at(path).and_then(Value::as_array).map_or(&[], Vec::as_slice)
    }

    /// Zero when the field is absent or not an unsigned integer.
    fn count(&self, path: &str) -> u64 {
        self.at(path).and_then(Value::as_u64).unwrap_or(0)
    }

    fn optional_index(&self, path: &str) -> Option<usize> {
        self.at(path)?.as_u64().map(|n| n as usize)
    }

    fn stream_index(&self) -> usize {
        self.optional_index("index").unwrap_or(0)
    }

    fn or(&self, path: &str, default: impl Into<Value>) -> Value {
        self.at(path).cloned().unwrap_or_else(|| default.into())
    }
}

impl JsonExt for Value {
    fn at(&self, path: &str) -> Option<&Value> {
        if path.starts_with('/') { self.pointer(path) } else { self.get(path) }
    }
}

impl JsonExt for Map<String, Value> {
    fn at(&self, path: &str) -> Option<&Value> {
        self.get(path)
    }
}

#[cfg(test)]
mod tests {
    use super::JsonExt;
    use serde_json::json;

    #[test]
    fn optional_indices_distinguish_zero_from_invalid_fields() {
        for value in [json!({}), json!({"index": null}), json!({"index": -1}), json!({"index": "0"}), json!({"index": 1.5})] {
            assert_eq!(value.optional_index("index"), None);
            assert_eq!(value.stream_index(), 0);
        }
        let value = json!({"index": 7, "on_call": 0});
        assert_eq!(value.optional_index("on_call"), Some(0));
        assert_eq!(value.stream_index(), 7);
    }
}

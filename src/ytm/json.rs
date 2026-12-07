//! Small helpers for InnerTube's deeply nested, frequently rearranged JSON. Parsers search for
//! renderers by name instead of hard-coding the path that leads to them.

use serde_json::Value;

/// The value at a `/`-separated pointer, e.g. `at(v, "/title/runs/0/text")`.
pub fn at<'a>(value: &'a Value, pointer: &str) -> Option<&'a Value> {
    value.pointer(pointer)
}

pub fn str_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str)
}

/// The text of a `{runs: […]}`, `{simpleText: …}` or `{content: …}` object.
pub fn text(value: &Value) -> Option<String> {
    if let Some(runs) = value.get("runs").and_then(Value::as_array) {
        return Some(
            runs.iter()
                .filter_map(|r| r.get("text").and_then(Value::as_str))
                .collect(),
        );
    }
    value
        .get("simpleText")
        .or_else(|| value.get("content"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// `text` of the object at `pointer`, or an empty string.
pub fn text_at(value: &Value, pointer: &str) -> String {
    value.pointer(pointer).and_then(text).unwrap_or_default()
}

/// The first value stored under `key`, depth first.
pub fn find<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => map
            .get(key)
            .or_else(|| map.values().find_map(|v| find(v, key))),
        Value::Array(list) => list.iter().find_map(|v| find(v, key)),
        _ => None,
    }
}

/// Visit every object entry depth first (arrays in order). When `visit` returns true for one,
/// the inside of that value is not searched again.
pub fn walk<'a>(value: &'a Value, visit: &mut impl FnMut(&str, &'a Value) -> bool) {
    match value {
        Value::Object(map) => {
            for (key, v) in map {
                if !visit(key, v) {
                    walk(v, visit);
                }
            }
        }
        Value::Array(list) => {
            for v in list {
                walk(v, visit);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn reads_every_text_shape() {
        assert_eq!(
            text(&json!({"runs": [{"text": "a"}, {"text": "b"}]})).as_deref(),
            Some("ab")
        );
        assert_eq!(text(&json!({"simpleText": "c"})).as_deref(), Some("c"));
        assert_eq!(text(&json!({"content": "d"})).as_deref(), Some("d"));
        assert_eq!(text(&json!({})), None);
    }

    #[test]
    fn finds_and_walks_nested_keys() {
        let v = json!({"a": [{"b": {"c": 1}}, {"c": 2}]});
        assert_eq!(find(&v, "c"), Some(&json!(1)));
        let mut seen = Vec::new();
        walk(&v, &mut |k, v| {
            if k == "c" {
                seen.push(v.clone());
            }
            k == "c"
        });
        assert_eq!(seen, [json!(1), json!(2)]);
    }
}

use serde_json::Value;

pub(super) enum Argument<'a> {
    Missing,
    Comparable(&'a Value),
    Uncomparable,
}

pub(super) fn argument_at<'a>(arguments: &'a Value, pointer: &str) -> Argument<'a> {
    match arguments.pointer(pointer) {
        None | Some(Value::Null) => Argument::Missing,
        Some(value) if value.is_string() || value.is_boolean() || value.as_i64().is_some() => {
            Argument::Comparable(value)
        }
        Some(_) => Argument::Uncomparable,
    }
}

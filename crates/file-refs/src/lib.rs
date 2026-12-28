//! One traversal for the Chat label mapper and the host's capability checks.
use serde_json::Value;

pub fn visit<E>(
    schema: &Value,
    value: &mut Value,
    f: &mut impl FnMut(&mut String, bool) -> Result<(), E>,
) -> Result<(), E> {
    match value {
        Value::String(id)
            if schema["format"] == "nelfie-image" || schema["format"] == "nelfie-file" =>
        {
            f(id, schema["format"] == "nelfie-image")?
        }
        Value::Object(fields) => {
            for (key, v) in fields {
                if let Some(property) = schema["properties"].get(key) {
                    visit(property, v, f)?;
                }
            }
        }
        Value::Array(items) => {
            if let Some(item) = schema.get("items") {
                for v in items {
                    visit(item, v, f)?;
                }
            }
        }
        _ => (),
    }
    Ok(())
}

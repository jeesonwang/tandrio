use std::borrow::Cow;

/// Generate a JSON Schema for type `T`.
///
/// Root `title`/`description` are stripped so the provider tool schema does not
/// duplicate the tool-level name and description.
pub fn generate_schema<T: schemars::JsonSchema>() -> serde_json::Value {
    let settings = schemars::generate::SchemaSettings::draft07().with(|s| {
        s.inline_subschemas = true;
    });
    let generator = settings.into_generator();
    let schema = generator.into_root_schema_for::<T>();
    let mut value = serde_json::to_value(&schema).unwrap_or_default();
    if let Some(obj) = value.as_object_mut() {
        obj.remove("title");
        obj.remove("description");
        if obj.get("type").and_then(|v| v.as_str()) == Some("object") {
            obj.entry("properties")
                .or_insert_with(|| serde_json::Value::Object(Default::default()));
            obj.entry("required")
                .or_insert_with(|| serde_json::Value::Array(Vec::new()));
        }
    }
    value
}

/// Schema helper so integers advertise `{ "type": "integer" }` without
/// schemars `format` / `minimum`.
pub struct IntegerSchema;

impl schemars::JsonSchema for IntegerSchema {
    fn schema_name() -> Cow<'static, str> {
        "integer_schema".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({ "type": "integer" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use schemars::JsonSchema;
    use serde::Deserialize;

    #[derive(Deserialize, JsonSchema)]
    #[allow(dead_code)]
    struct SampleArgs {
        required: String,
        #[serde(default)]
        optional: Option<u64>,
    }

    #[test]
    fn generate_schema_strips_root_title_and_description() {
        let schema = generate_schema::<SampleArgs>();
        assert!(
            schema.get("title").is_none(),
            "root title must be stripped: {schema}"
        );
        assert!(
            schema.get("description").is_none(),
            "root description must be stripped: {schema}"
        );
        assert!(schema.get("$schema").is_some(), "$schema must be retained");
        assert!(
            schema["properties"]
                .as_object()
                .is_some_and(|p| p.contains_key("required")),
            "per-property schema must be retained: {schema}"
        );
        assert_eq!(schema["required"], serde_json::json!(["required"]));
    }

    #[derive(Deserialize, JsonSchema)]
    #[allow(dead_code)]
    struct SampleIntArgs {
        #[schemars(with = "IntegerSchema")]
        count: i32,
    }

    #[test]
    fn integer_schema_is_type_integer_without_format_or_minimum() {
        let schema = generate_schema::<SampleIntArgs>();
        let count = &schema["properties"]["count"];
        assert_eq!(count["type"], "integer", "{schema}");
        assert!(count.get("format").is_none(), "{schema}");
        assert!(count.get("minimum").is_none(), "{schema}");
    }
}

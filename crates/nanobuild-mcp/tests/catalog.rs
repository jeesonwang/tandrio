use nanobuild_mcp::{normalize_input_schema, qualified_name, McpError};

#[test]
fn rejects_ambiguous_name_and_normalizes_empty_schema() {
    use nanobuild_mcp::{normalize_input_schema, qualified_name};
    assert_eq!(qualified_name("docs", "search").unwrap(), "docs__search");
    assert!(qualified_name("a__b", "c").is_err());
    assert!(qualified_name("a", &"x".repeat(64)).is_err());
    assert_eq!(
        normalize_input_schema(serde_json::json!({})).unwrap(),
        serde_json::json!({"type":"object", "properties":{}})
    );
    assert!(normalize_input_schema(serde_json::json!({"type":"array"})).is_err());
}

#[test]
fn preserves_object_schema_fields() {
    let schema = serde_json::json!({
        "type": "object",
        "properties": {"q": {"type": "string", "enum": ["a", "b"]}},
        "required": ["q"],
        "$defs": {"t": {"type": "string"}}
    });
    assert_eq!(normalize_input_schema(schema.clone()).unwrap(), schema);
}

#[test]
fn fills_missing_object_type_and_properties() {
    assert_eq!(
        normalize_input_schema(serde_json::json!({"properties": {}})).unwrap(),
        serde_json::json!({"type":"object", "properties":{}})
    );
    assert_eq!(
        normalize_input_schema(serde_json::json!({"type":"object"})).unwrap(),
        serde_json::json!({"type":"object", "properties":{}})
    );
}

#[test]
fn rejects_non_object_json_schema() {
    assert!(normalize_input_schema(serde_json::json!([])).is_err());
    assert!(normalize_input_schema(serde_json::json!("object")).is_err());
}

#[test]
fn qualified_name_rejects_empty_and_illegal_segments() {
    assert!(qualified_name("", "t").is_err());
    assert!(qualified_name("s", "").is_err());
    assert!(qualified_name("s.t", "tool").is_err());
    assert!(matches!(
        qualified_name("s", "tool__x"),
        Err(McpError::InvalidCatalog(_))
    ));
}

#[test]
fn explicit_non_object_schema_is_invalid_catalog() {
    let err = normalize_input_schema(serde_json::json!({"type": "array"})).unwrap_err();
    assert!(matches!(err, McpError::InvalidCatalog(_)));
    assert!(err.to_string().to_lowercase().contains("object"));
}

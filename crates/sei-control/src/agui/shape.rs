//! Checks a value against the shapes of a published JSON Schema: what is known has to fit, and what
//! is not known is left out with a warning, so that a newer sender is still understood.
//!
//! From the crate `ag-ui` 1.0.0 (src/protocol.rs), https://github.com/KimSoungRyoul/ag-ui-rust,
//! Copyright its authors, MIT License. It is private there. Here it takes any schema.
use serde_json::{Map, Value};

type Result<T> = std::result::Result<T, String>;

/// Check `value` against the definition `name` in `all`.
pub(crate) fn fit(
    all: &Value,
    name: &str,
    mut value: Value,
    warnings: &mut Vec<String>,
) -> Result<Value> {
    let shape = all.pointer(&format!("/$defs/{name}"));
    let shape = shape.ok_or_else(|| format!("missing schema definition {name}"))?;
    if !normalize(all, &mut value, shape, "", warnings)? {
        return Err(format!("{name} has an unrecognised required value"));
    }
    Ok(value)
}

/// The start of something a sender wrote, safe to show on one line.
fn excerpt(text: &str, pointer: bool) -> String {
    let short: String = text.chars().take(64).flat_map(char::escape_debug).collect();
    match pointer {
        true => short.replace('~', "~0").replace('/', "~1"),
        false => short,
    }
}

/// Returns `false` for an unknown union member, which the parent removes from
/// its optional position or list. A malformed known member returns an error.
fn normalize(
    all: &Value,
    value: &mut Value,
    shape: &Value,
    path: &str,
    warnings: &mut Vec<String>,
) -> Result<bool> {
    if let Some(reference) = shape.get("$ref").and_then(Value::as_str) {
        let name = reference
            .strip_prefix("#/$defs/")
            .ok_or_else(|| format!("unsupported schema reference {reference}"))?;
        let definition = all
            .pointer(&format!("/$defs/{name}"))
            .ok_or_else(|| format!("missing schema definition {name}"))?;
        if !normalize(all, value, definition, path, warnings)? {
            return Ok(false);
        }
        // JSON Schema combines `$ref` with adjacent keywords. In particular,
        // RunAgentInput.state references open State while forbidding null here.
        // Nothing below reads `$ref`, so the adjacent keywords are checked in
        // place rather than on a copy of the shape without it.
    }

    if let Some(branches) = shape.get("oneOf").and_then(Value::as_array) {
        if let Some(branch) = selected_branch(all, value, branches) {
            return normalize(all, value, branch, path, warnings);
        }
        if let Some(tag) = unknown_discriminator(all, value, branches) {
            warnings.push(format!(
                "unrecognised union member \"{}\" at {}",
                excerpt(tag, false),
                display_path(path)
            ));
            return Ok(false);
        }
        return Err(format!(
            "{} does not match a known union member",
            display_path(path)
        ));
    }

    if let Some(expected) = shape.get("type").and_then(Value::as_str)
        && !type_matches(value, expected)
    {
        return Err(format!("{} must be {expected}", display_path(path)));
    }
    if shape.pointer("/not/type").and_then(Value::as_str) == Some("null") && value.is_null() {
        return Err(format!("{} must not be null", display_path(path)));
    }
    if let Some(minimum) = shape.get("minimum").and_then(Value::as_f64)
        && value.as_f64().is_some_and(|number| number < minimum)
    {
        return Err(format!("{} must be at least {minimum}", display_path(path)));
    }
    if let Some(maximum) = shape.get("maximum").and_then(Value::as_f64)
        && value.as_f64().is_some_and(|number| number > maximum)
    {
        return Err(format!("{} must be at most {maximum}", display_path(path)));
    }
    // JSON Schema's integer type is mathematical: `1.0` and `1e0` are
    // integers too. Canonicalize only after checking numeric bounds so serde's
    // integer types receive the same value, without truncating or saturating.
    if shape.get("type").and_then(Value::as_str) == Some("integer")
        && !value.is_i64()
        && !value.is_u64()
    {
        let number = value.as_f64().expect("integer type was checked above");
        *value = if number >= i64::MIN as f64 && number < -(i64::MIN as f64) {
            Value::from(number as i64)
        } else if number >= 0.0 && number < u64::MAX as f64 {
            Value::from(number as u64)
        } else {
            return Err(format!(
                "{} integer is outside the supported range",
                display_path(path)
            ));
        };
    }
    if let Some(pattern) = shape.get("pattern").and_then(Value::as_str) {
        if pattern != "^(/([^/~]|~[01])*)*$" {
            return Err(format!(
                "unsupported schema pattern at {}: {pattern}",
                display_path(path)
            ));
        }
        if value.as_str().is_some_and(|text| !is_json_pointer(text)) {
            return Err(format!(
                "{} must be an RFC 6901 JSON Pointer",
                display_path(path)
            ));
        }
    }
    if let Some(allowed) = shape.get("enum").and_then(Value::as_array)
        && !allowed.contains(value)
    {
        warnings.push(format!(
            "unrecognised enum member at {}",
            display_path(path)
        ));
        return Ok(false);
    }
    if let Some(constant) = shape.get("const")
        && value != constant
    {
        return Err(format!("{} must equal {constant}", display_path(path)));
    }

    if let Some(items) = value.as_array_mut() {
        if let Some(item_schema) = shape.get("items") {
            // One pass, so pruning stays linear. `index` counts every member
            // read, kept or not: a path names the member's position in the
            // input, which is where the producer can find it.
            let mut index = 0;
            let mut failure = None;
            items.retain_mut(|item| {
                if failure.is_some() {
                    return true;
                }
                let member_path = format!("{path}/{index}");
                index += 1;
                match normalize(all, item, item_schema, &member_path, warnings) {
                    Ok(keep) => keep,
                    Err(error) => {
                        failure = Some(error);
                        true
                    }
                }
            });
            if let Some(error) = failure {
                return Err(error);
            }
        }
        if let Some(minimum) = shape.get("minItems").and_then(Value::as_u64)
            && items.len() < minimum as usize
        {
            return Err(format!(
                "{} must contain at least {minimum} item(s)",
                display_path(path)
            ));
        }
        return Ok(true);
    }

    if let Some(object) = value.as_object_mut() {
        let properties = known_properties(all, shape)?;
        let required = required_fields(all, shape)?;
        for (name, property) in &properties {
            if let Some(member) = object.get_mut(name) {
                let member_path = format!("{path}/{}", name.replace('~', "~0").replace('/', "~1"));
                if !normalize(all, member, property, &member_path, warnings)? {
                    if required.contains(name) {
                        warnings.push(format!(
                            "dropped containing value at {} because {member_path} is required",
                            display_path(path)
                        ));
                        return Ok(false);
                    }
                    object.remove(name);
                }
            } else if required.contains(name) {
                return Err(format!(
                    "{} is missing required field {name}",
                    display_path(path)
                ));
            }
        }
        let closed = shape.get("unevaluatedProperties") == Some(&Value::Bool(false))
            || shape.get("additionalProperties") == Some(&Value::Bool(false));
        if closed {
            object.retain(|name, _| {
                let known = properties.contains_key(name);
                if !known {
                    warnings.push(format!(
                        "unrecognised property at {path}/{}",
                        excerpt(name, true)
                    ));
                }
                known
            });
        }
    }
    Ok(true)
}

fn is_json_pointer(pointer: &str) -> bool {
    if !pointer.is_empty() && !pointer.starts_with('/') {
        return false;
    }
    let mut chars = pointer.chars();
    while let Some(c) = chars.next() {
        if c == '~' && !matches!(chars.next(), Some('0' | '1')) {
            return false;
        }
    }
    true
}

fn selected_branch<'a>(all: &Value, value: &Value, branches: &'a [Value]) -> Option<&'a Value> {
    if let Some(object) = value.as_object()
        && let Some(branch) = branches.iter().find(|branch| {
            let definition = resolve(all, branch).unwrap_or(branch);
            definition
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|properties| {
                    properties.iter().any(|(name, property)| {
                        property
                            .get("const")
                            .is_some_and(|constant| object.get(name) == Some(constant))
                    })
                })
        })
    {
        return Some(branch);
    }
    let mut matching = branches.iter().filter(|branch| {
        resolve(all, branch)
            .unwrap_or(branch)
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|expected| type_matches(value, expected))
    });
    let candidate = matching.next()?;
    matching.next().is_none().then_some(candidate)
}

/// The object's value for the discriminator every branch declares, if it has
/// one. Called once no branch matched, so it names a member this version does
/// not know.
fn unknown_discriminator<'a>(all: &Value, value: &'a Value, branches: &[Value]) -> Option<&'a str> {
    let object = value.as_object()?;
    ["type", "role", "op"].iter().find_map(|name| {
        let tag = object.get(*name)?.as_str()?;
        branches
            .iter()
            .all(|branch| {
                resolve(all, branch)
                    .unwrap_or(branch)
                    .pointer(&format!("/properties/{name}/const"))
                    .is_some()
            })
            .then_some(tag)
    })
}

fn resolve<'a>(all: &'a Value, shape: &Value) -> Option<&'a Value> {
    let name = shape.get("$ref")?.as_str()?.strip_prefix("#/$defs/")?;
    all.pointer(&format!("/$defs/{name}"))
}

fn known_properties(all: &Value, shape: &Value) -> Result<Map<String, Value>> {
    let mut result = Map::new();
    if let Some(properties) = shape.get("properties").and_then(Value::as_object) {
        result.extend(properties.clone());
    }
    if let Some(composed) = shape.get("allOf").and_then(Value::as_array) {
        for part in composed {
            let part = resolve(all, part).unwrap_or(part);
            result.extend(known_properties(all, part)?);
        }
    }
    Ok(result)
}

fn required_fields(all: &Value, shape: &Value) -> Result<Vec<String>> {
    let mut required = shape
        .get("required")
        .and_then(Value::as_array)
        .map(|array| {
            array
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if let Some(composed) = shape.get("allOf").and_then(Value::as_array) {
        for part in composed {
            required.extend(required_fields(all, resolve(all, part).unwrap_or(part))?);
        }
    }
    Ok(required)
}

fn type_matches(value: &Value, expected: &str) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => {
            value.is_i64()
                || value.is_u64()
                || value
                    .as_f64()
                    .is_some_and(|number| number.is_finite() && number.fract() == 0.0)
        }
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => false,
    }
}

fn display_path(path: &str) -> &str {
    if path.is_empty() { "/" } else { path }
}

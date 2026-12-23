//! The part of JSON Schema that says what goes into and comes out of a plugin. A word that is not
//! in it is refused, because a rule that nobody checks is none.
use crate::{Invalid, no};
use serde_json::{Map, Value};

const DEEPEST: usize = 32;
const TYPES: [&str; 7] = [
    "object", "array", "string", "integer", "number", "boolean", "null",
];

/// Make sure that everything in `schema` can be checked.
pub fn check(schema: &Value) -> Result<(), Invalid> {
    known(schema, DEEPEST)
}

fn known(schema: &Value, deeper: usize) -> Result<(), Invalid> {
    let Some(schema) = schema.as_object().filter(|_| deeper > 0) else {
        return no("a schema is an object, at most 32 levels deep");
    };
    for (word, value) in schema {
        let good = match word.as_str() {
            "type" => value.as_str().is_some_and(|name| TYPES.contains(&name)),
            "enum" => value.as_array().is_some_and(|all| !all.is_empty()),
            "const" => true,
            "title" | "description" => value.is_string(),
            "additionalProperties" => value.is_boolean(),
            "required" => (value.as_array()).is_some_and(|all| all.iter().all(Value::is_string)),
            "minLength" | "maxLength" | "minItems" | "maxItems" => value.is_u64(),
            "minimum" | "maximum" => value.is_number(),
            "items" => {
                known(value, deeper - 1)?;
                true
            }
            "properties" => match value.as_object() {
                Some(all) => {
                    all.values().try_for_each(|one| known(one, deeper - 1))?;
                    true
                }
                None => false,
            },
            _ => return no(format!("its schema has {word:?}, which Sei cannot check")),
        };
        if !good {
            return no(format!("its schema has a wrong {word:?}"));
        }
    }
    Ok(())
}

/// Whether `value` is what a checked `schema` says. The answer names the first place that is not.
pub fn fits(schema: &Value, value: &Value) -> Result<(), Invalid> {
    at(schema, value, &mut String::new())
}

fn at(schema: &Value, value: &Value, place: &mut String) -> Result<(), Invalid> {
    let empty = Map::new();
    let schema = schema.as_object().unwrap_or(&empty);
    let wrong = |place: &str, why: String| match place {
        "" => no(why),
        place => no(format!("{}: {why}", &place[1..])),
    };
    let least = |word: &str| schema.get(word).and_then(Value::as_u64).unwrap_or(0) as usize;
    let most =
        |word: &str| (schema.get(word).and_then(Value::as_u64)).map_or(usize::MAX, |n| n as usize);
    if let Some(kind) = schema.get("type").and_then(Value::as_str) {
        let is = match kind {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            // 3.0 is an integer too.
            "integer" => value.as_f64().is_some_and(|n| n.fract() == 0.0),
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            _ => value.is_null(),
        };
        if !is {
            return wrong(place, format!("it is no {kind}"));
        }
    }
    let one_of =
        (schema.get("enum").and_then(Value::as_array)).is_none_or(|all| all.contains(value));
    if !one_of || schema.get("const").is_some_and(|only| only != value) {
        return wrong(place, "it is none of the values that are allowed".into());
    }
    match value {
        Value::String(text) => {
            let length = text.chars().count();
            if length < least("minLength") || length > most("maxLength") {
                return wrong(place, format!("it has {length} characters"));
            }
        }
        Value::Number(number) => {
            let bound = |word: &str| schema.get(word).and_then(Value::as_f64);
            let number = number.as_f64().unwrap_or(f64::NAN);
            if bound("minimum").is_some_and(|least| number < least)
                || bound("maximum").is_some_and(|most| number > most)
            {
                return wrong(place, format!("{number} is out of range"));
            }
        }
        Value::Array(all) => {
            if all.len() < least("minItems") || all.len() > most("maxItems") {
                return wrong(place, format!("it has {} items", all.len()));
            }
            if let Some(items) = schema.get("items") {
                for (n, one) in all.iter().enumerate() {
                    below(place, &n.to_string(), |place| at(items, one, place))?;
                }
            }
        }
        Value::Object(all) => {
            for name in schema
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let name = name.as_str().unwrap_or_default();
                if !all.contains_key(name) {
                    return wrong(place, format!("{name} is missing"));
                }
            }
            let known = schema
                .get("properties")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            for (name, one) in all {
                match known.get(name) {
                    Some(schema) => below(place, name, |place| at(schema, one, place))?,
                    None if schema.get("additionalProperties") == Some(&Value::Bool(false)) => {
                        return wrong(place, format!("{name:?} is not known"));
                    }
                    None => {}
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn below<T>(place: &mut String, name: &str, f: impl FnOnce(&mut String) -> T) -> T {
    let before = place.len();
    place.push('.');
    place.push_str(name);
    let done = f(place);
    place.truncate(before);
    done
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_value_is_held_against_every_word_of_its_schema() {
        let schema = json!({
            "type": "object", "required": ["name"], "additionalProperties": false,
            "properties": {
                "name": { "type": "string", "minLength": 1, "maxLength": 3 },
                "tries": { "type": "integer", "minimum": 0, "maximum": 5 },
                "state": { "enum": ["ok", null] },
                "all": { "type": "array", "minItems": 1, "maxItems": 2, "items": { "type": "boolean" } }
            }
        });
        check(&schema).unwrap();
        for good in [
            json!({ "name": "äöü" }),
            json!({ "name": "a", "tries": 5.0, "state": null, "all": [true] }),
        ] {
            fits(&schema, &good).unwrap();
        }
        for (bad, why) in [
            (json!([]), "no object"),
            (json!({}), "name is missing"),
            (json!({ "name": "" }), "name: it has 0"),
            (json!({ "name": "four" }), "name: it has 4"),
            (json!({ "name": "a", "more": 1 }), "\"more\" is not known"),
            (
                json!({ "name": "a", "tries": 1.5 }),
                "tries: it is no integer",
            ),
            (json!({ "name": "a", "tries": -1 }), "out of range"),
            (json!({ "name": "a", "tries": 6 }), "out of range"),
            (json!({ "name": "a", "state": "bad" }), "state: it is none"),
            (json!({ "name": "a", "all": [] }), "0 items"),
            (json!({ "name": "a", "all": [true, true, true] }), "3 items"),
            (
                json!({ "name": "a", "all": [true, 1] }),
                "all.1: it is no boolean",
            ),
        ] {
            let said = fits(&schema, &bad).unwrap_err().0;
            assert!(said.contains(why), "{bad}: {said}");
        }
        for bad in [
            json!(true),
            json!({ "pattern": "a+" }),
            json!({ "type": ["string", "null"] }),
            json!({ "properties": { "a": { "$ref": "#" } } }),
            json!({ "items": { "format": "email" } }),
            json!({ "maxLength": -1 }),
            json!({ "enum": [] }),
        ] {
            assert!(check(&bad).is_err(), "{bad}");
        }
        let deep = (0..40).fold(json!({}), |inner, _| json!({ "items": inner }));
        assert!(check(&deep).is_err());
    }
}

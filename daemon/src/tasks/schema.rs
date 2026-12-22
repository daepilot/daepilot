//! An app's JSON Schema, and an agent's answer held against it.

use serde_json::Value;

pub struct Schema {
    pub raw: Value,
    check: jsonschema::Validator,
}

impl Schema {
    /// Err: not a schema, or one that points outside itself (nothing is fetched).
    pub fn new(raw: Value) -> Result<Schema, String> {
        if !raw.is_object() {
            return Err("schema: not an object".into());
        }
        let check = jsonschema::validator_for(&raw).map_err(|e| format!("schema: {e}"))?;
        Ok(Schema { raw, check })
    }

    /// The answer as data: `data` if the agent gave some, else the JSON in `text`. Err: what is wrong with it.
    pub fn check(&self, text: &str, data: Option<Value>) -> Result<Value, String> {
        let v = data.or_else(|| json_in(text)).ok_or("it isn't JSON")?;
        let wrong: Vec<String> = self
            .check
            .iter_errors(&v)
            .take(5)
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect();
        if wrong.is_empty() {
            Ok(v)
        } else {
            Err(wrong.join("; "))
        }
    }

    /// Put after a prompt for an agent that takes no schema.
    pub fn instruction(&self) -> String {
        format!(
            "Answer with one JSON value that matches this JSON Schema, and nothing else:\n{}",
            self.raw
        )
    }
}

/// The JSON in an answer: all of it, or what is between its first and last bracket (a code fence, a word before it).
fn json_in(text: &str) -> Option<Value> {
    let text = text.trim();
    serde_json::from_str(text).ok().or_else(|| {
        let from = text.find(['{', '['])?;
        let to = text.rfind(['}', ']'])?;
        serde_json::from_str(text.get(from..=to)?).ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn answers_are_checked() {
        let s = Schema::new(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object", "properties": { "n": { "$ref": "#/$defs/n" } }, "required": ["n"],
            "$defs": { "n": { "type": "integer", "minimum": 1 } }
        }))
        .unwrap();
        assert_eq!(
            s.check("```json\n{\"n\": 2}\n```", None).unwrap(),
            json!({ "n": 2 })
        );
        assert_eq!(
            s.check("ignored", Some(json!({ "n": 3 }))).unwrap(),
            json!({ "n": 3 })
        );
        assert!(s.check("{\"n\": 0}", None).unwrap_err().contains("/n"));
        assert!(s.check("sorry", None).unwrap_err().contains("JSON"));
        assert!(s.check("} {", None).is_err());
    }

    #[test]
    fn a_bad_schema_is_refused_and_nothing_is_fetched() {
        for bad in [
            json!({ "type": "nope" }),
            json!([]),
            json!({ "$ref": "https://example.com/a.json" }),
            json!({ "$ref": "file:///etc/passwd" }),
        ] {
            assert!(Schema::new(bad.clone()).is_err(), "{bad}");
        }
        // one that goes round in circles ends all the same
        assert!(
            Schema::new(json!({ "$ref": "#" }))
                .unwrap()
                .check("1", None)
                .is_ok()
        );
    }
}

//! An app's JSON Schema, and an agent's answer held against it.

use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::thread;
use std::time::Duration;

/// A few lines of schema can take years to check (each step refers to the next one twice).
const CHECK_MAX: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });

pub struct Schema {
    pub raw: Value,
    check: Arc<jsonschema::Validator>,
    /// a check took too long: it can't be stopped, so there is no second one
    stuck: AtomicBool,
}

impl Schema {
    /// Err: not a schema, or one that points outside itself (nothing is fetched).
    pub fn new(raw: Value) -> Result<Schema, String> {
        if !raw.is_object() {
            return Err("schema: not an object".into());
        }
        let check = jsonschema::validator_for(&raw).map_err(|e| format!("schema: {e}"))?;
        Ok(Schema {
            raw,
            check: Arc::new(check),
            stuck: AtomicBool::new(false),
        })
    }

    /// The answer as data: `data` if the agent gave some, else the JSON in `text`. Err: what is wrong with it.
    pub fn check(&self, text: &str, data: Option<Value>) -> Result<Value, String> {
        let v = data.or_else(|| json_in(text)).ok_or("it isn't JSON")?;
        let late = || Err("the schema takes too long to check".into());
        if self.stuck.load(Ordering::SeqCst) {
            return late();
        }
        let ((tx, rx), check) = (channel(), self.check.clone());
        thread::spawn(move || {
            let wrong: Vec<String> = check
                .iter_errors(&v)
                .take(5)
                .map(|e| format!("{}: {e}", e.instance_path()))
                .collect();
            let _ = tx.send(if wrong.is_empty() {
                Ok(v)
            } else {
                Err(wrong.join("; "))
            });
        });
        rx.recv_timeout(CHECK_MAX).unwrap_or_else(|_| {
            self.stuck.store(true, Ordering::SeqCst);
            late()
        })
    }

    /// Whether it says that the answer is an object.
    pub fn is_object(&self) -> bool {
        self.raw["type"] == "object"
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

    /// Its task would run for ever, and hold one of the few places all apps share.
    #[test]
    fn a_schema_that_takes_years_is_given_up() {
        let mut defs = json!({ "a40": { "type": "integer" } });
        for i in 0..40 {
            let next = json!({ "$ref": format!("#/$defs/a{}", i + 1) });
            defs[format!("a{i}")] = json!({ "allOf": [next, next] });
        }
        let s = Schema::new(json!({ "$defs": defs, "$ref": "#/$defs/a0" })).unwrap();
        let begun = std::time::Instant::now();
        for _ in 0..2 {
            assert!(s.check("[]", None).unwrap_err().contains("too long"));
        }
        assert!(begun.elapsed() < CHECK_MAX * 2);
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

//! The agent of a test: a closure in place of the user's.

use daepilot_protocol::{ErrorKind, Failure};
use serde_json::Value;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// What the agent is asked, and what it can do before it answers.
pub struct Turn<'a> {
    /// what this turn asks
    pub prompt: String,
    /// the prompts before it in the same conversation
    pub earlier: Vec<String>,
    /// `TaskRun::schema`
    pub schema: Option<Value>,
    /// the folder it works in, if the task has one
    pub folder: Option<PathBuf>,
    pub(super) stage: &'a mut dyn Stage,
}

impl Turn<'_> {
    /// Writes a piece of the answer.
    pub fn say(&mut self, text: &str) {
        self.stage.say(text);
    }

    /// Asks to use a tool, `Write` or `Bash` for example, and tells whether it may. Nothing is done: the test does what
    /// is to be seen of it. What the agent says next starts its answer over.
    pub fn wants(&mut self, tool: &str, input: Value) -> bool {
        self.stage.wants(tool, input)
    }
}

/// Where a turn is played.
pub(super) trait Stage {
    fn say(&mut self, text: &str);
    fn wants(&mut self, tool: &str, input: Value) -> bool;
    /// what was said since the answer last started over
    fn said(&self) -> String;
}

type Play = Arc<dyn Fn(&mut Turn) -> Result<Value, Failure> + Send + Sync>;

/// Can be changed at any time, for the next turn.
#[derive(Clone)]
pub(super) struct Script(Arc<Mutex<Play>>);

impl Default for Script {
    fn default() -> Script {
        let echo: Play = Arc::new(|turn| Ok(turn.prompt.clone().into()));
        Script(Arc::new(Mutex::new(echo)))
    }
}

impl Script {
    pub fn set<R: Into<Value>>(
        &self,
        f: impl Fn(&mut Turn) -> Result<R, Failure> + Send + Sync + 'static,
    ) {
        *self.0.lock().unwrap() = Arc::new(move |turn| f(turn).map(Into::into));
    }

    /// Plays a turn to its end: the answer as text, and as data when there is a schema.
    pub fn play(&self, mut turn: Turn) -> Result<(String, Option<Value>), Failure> {
        let play = self.0.lock().unwrap().clone();
        let answer = catch_unwind(AssertUnwindSafe(|| play(&mut turn))).unwrap_or_else(|_| {
            let words = "the scripted agent panicked";
            Err(Failure::new(ErrorKind::AgentFailed, words))
        })?;
        let text = match &answer {
            Value::Null => turn.stage.said(),
            Value::String(text) => text.clone(),
            data => data.to_string(),
        };
        if turn.schema.is_some() {
            return Ok((text, Some(answer)));
        }
        if turn.stage.said().is_empty() {
            // as an agent does, a word at a time
            text.split_inclusive(' ').for_each(|word| turn.say(word));
        }
        Ok((text, None))
    }
}

/// Whether `data` has what a JSON Schema asks for, as far as a fake daemon looks: `type`, `enum`, `required`,
/// `properties` and `items`.
pub(super) fn fits(schema: &Value, data: &Value) -> Result<(), String> {
    let is = |t: &Value| match t.as_str() {
        Some("object") => data.is_object(),
        Some("array") => data.is_array(),
        Some("string") => data.is_string(),
        Some("number") => data.is_number(),
        Some("integer") => data.as_f64().is_some_and(|n| n.fract() == 0.0),
        Some("boolean") => data.is_boolean(),
        Some("null") => data.is_null(),
        _ => true,
    };
    let types = &schema["type"];
    if !types
        .as_array()
        .map_or_else(|| is(types), |any| any.iter().any(is))
    {
        return Err(format!("{data} is not of type {types}"));
    }
    if schema["enum"].as_array().is_some_and(|e| !e.contains(data)) {
        return Err(format!("{data} is not one of {}", schema["enum"]));
    }
    let object = data.as_object();
    if let Some(object) = object {
        let required = schema["required"].as_array().into_iter().flatten();
        for name in required.filter_map(Value::as_str) {
            if !object.contains_key(name) {
                return Err(format!("{name} is missing"));
            }
        }
    }
    for (name, value) in object.into_iter().flatten() {
        fits(&schema["properties"][name], value).map_err(|e| format!("{name}: {e}"))?;
    }
    let mut items = data.as_array().into_iter().flatten();
    items.try_for_each(|i| fits(&schema["items"], i))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn data_that_does_not_fit_is_seen() {
        let schema = json!({
            "type": "object",
            "properties": { "stars": { "type": "integer" }, "tags": { "type": "array", "items": { "enum": ["a", "b"] } } },
            "required": ["stars"],
        });
        for good in [
            json!({ "stars": 3 }),
            json!({ "stars": 3.0, "tags": ["a"], "more": 1 }),
        ] {
            assert_eq!(fits(&schema, &good), Ok(()));
        }
        for (bad, why) in [
            (json!("3"), "is not of type"),
            (json!({}), "stars is missing"),
            (json!({ "stars": 3.5 }), "stars: 3.5 is not of type"),
            (json!({ "stars": 3, "tags": ["c"] }), "is not one of"),
        ] {
            assert!(fits(&schema, &bad).unwrap_err().contains(why), "{bad}");
        }
    }
}

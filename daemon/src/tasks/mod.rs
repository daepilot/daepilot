//! Stand-in until the tasks part is merged.
use crate::module::{Approver, Caller, Ctx, Method, Module};
use daepilot_protocol::Failure;
use serde_json::Value;
use std::sync::Arc;
pub struct Tasks;
impl Tasks {
    pub fn new(_: Ctx, _: Arc<dyn Approver>) -> Arc<Tasks> {
        Arc::new(Tasks)
    }
}
impl Module for Tasks {
    fn methods(&self) -> &'static [Method] {
        &[]
    }
    fn call(&self, _: &Caller, m: &str, _: Value) -> Result<Value, Failure> {
        Err(Failure::internal(m))
    }
}

//! The real daemon: which parts it's made of. The only place that knows them all.

use crate::approvals::Approvals;
use crate::extensions::Extensions;
use crate::module::{Accept, Ctx};
use crate::process::Processes;
use crate::remote::Remote;
use crate::server::Modules;
use crate::tasks::Tasks;

pub fn modules(ctx: Ctx, accept: Accept) -> Modules {
    let processes = Processes::new(ctx.clone());
    let approvals = Approvals::new(ctx.clone());
    let tasks = Tasks::new(ctx.clone(), approvals.clone());
    let extensions = Extensions::new(ctx.clone());
    let remote = Remote::new(ctx, accept);
    let (e, r) = (extensions.clone(), remote.clone());
    Modules {
        all: vec![
            processes,
            approvals,
            tasks,
            extensions.clone(),
            remote.clone(),
        ],
        extensions: Some(extensions),
        devices: Some(remote),
        started: vec![
            Box::new(move |url| e.started(url)),
            Box::new(move |_| r.started()),
        ],
    }
}

//! Testing tools. A tool is a pair:
//!
//! - a backend: a [`Harness`] here, one module per tool (`strix.rs`), which
//!   turns a run request into the fixed command it launches and reads its
//!   exit code, and may answer pre-run checks its form asks for;
//! - a UI: `ui/src/tools/<ui>/` in this crate, registered in
//!   `ui/src/tools/registry.js` under the harness's [`Harness::ui`] key.
//!
//! Glitch owns everything around them: how many runs are active at once
//! (each harness's [`Harness::max_concurrent`], and at most
//! [`crate::runs::MAX_ACTIVE_RUNS`] per VM, so different tools run side by
//! side), run records and output under the workspace, cancellation, report
//! listing, and the shared run views (history, live output, reports) the
//! tool UIs compose. A harness whose UI is not registered gets Glitch's
//! generic page.
//!
//! To add a tool: write `<id>.rs` implementing [`Harness`], add it to
//! [`all`], and add `ui/src/tools/<id>/` with its registry entry. Callers
//! can never supply an executable, a shell command, a model override or
//! arbitrary flags: the harness builds argv itself.
//!
//! A harness that returns [`Harness::agent_tool`] is also a tool Glitch's
//! parent agent ([`crate::agent`]) can call, through the same
//! [`crate::runs::Runs::start`] and the same [`Harness::launch`].

use std::collections::BTreeMap;

use serde_json::Value;

pub use crate::runs::RunStatus;

mod address;
mod apitest;
pub mod engagement;
mod imagescan;
mod mantis;
mod openhack;
mod report;
pub(crate) mod requested;
mod sourcescan;
mod strix;
mod surface;
pub mod workspace;

pub(crate) use strix::retest_target;

/// What a harness launches for one run, and how the run is listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub argv: Vec<String>,
    /// What is being tested, as the run's title.
    pub target: String,
    /// The harness's own depth or profile name, shown beside the title.
    pub mode: String,
    pub instruction: String,
    /// The validated request fields the run was started with, beyond the
    /// ones above (a branch, a source run), so its UI can run it again.
    pub params: Value,
}

pub trait Harness: Send + Sync {
    /// Stable id, recorded on every run.
    fn id(&self) -> &'static str;
    fn label(&self) -> &'static str;
    /// The Glitch UI tool that drives this harness.
    fn ui(&self) -> &'static str {
        self.id()
    }
    /// Validate a run request and build the command. The error is shown to
    /// the user as is.
    fn launch(&self, request: &Value) -> Result<Launch, String>;
    /// A check the tool's form runs before starting (Mantis: is the
    /// repository reachable, and which branches does it have). Blocking;
    /// the error is shown to the user as is.
    fn check(&self, _request: &Value) -> Result<Value, String> {
        Err("This tool has no checks".into())
    }
    /// The run's final status for an exit code: `Completed`, `Findings` or
    /// `Failed`.
    fn outcome(&self, code: i32) -> RunStatus;
    /// How many runs of this harness may be active at once in the VM
    /// (0 counts as 1). Default 1: right for a tool that owns a shared
    /// resource (Strix's sandbox) or is costly (Mantis's tokens). A fast,
    /// self-contained tool may allow more. Runs of other harnesses never
    /// count; the VM-wide ceiling [`crate::runs::MAX_ACTIVE_RUNS`] still
    /// applies.
    fn max_concurrent(&self) -> usize {
        1
    }
    /// How the parent agent calls this tool: a function name, a description
    /// written for a model, and the JSON Schema of the request fields it may
    /// set. `None` keeps the tool hand-run only.
    fn agent_tool(&self) -> Option<AgentTool> {
        None
    }
    /// Rewrite an agent's request before `launch`, using what the operator
    /// has confirmed in the session. [`Hold::Approval`] pauses the session
    /// until the operator answers; [`Hold::Refused`] goes back to the model.
    /// Blocking. Default: pass the request through.
    fn prepare_agent_request(
        &self,
        request: Value,
        _session: &SessionGrants,
    ) -> Result<Value, Hold> {
        Ok(request)
    }
}

/// A harness as a function the parent agent may call.
pub struct AgentTool {
    pub name: &'static str,
    pub description: &'static str,
    /// JSON Schema of the request; only its `properties` reach the harness.
    pub parameters: Value,
}

/// What the operator has confirmed in one agent session.
#[derive(Debug, Default, Clone)]
pub struct SessionGrants {
    /// Engagement boundaries by exact lowercase host, as
    /// [`Harness::launch`] normalized them.
    pub boundaries: BTreeMap<String, Value>,
}

/// Something only the operator can decide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Approval {
    /// A live scan of `host` needs the operator's engagement boundary.
    EngagementBoundary { host: String, target: String },
}

/// Why an agent's request does not start a run now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hold {
    Approval(Approval),
    /// Told to the model as is.
    Refused(String),
}

/// Every tool this VM offers, in sidebar order.
pub fn all() -> Vec<Box<dyn Harness>> {
    vec![
        Box::new(strix::Strix),
        Box::new(mantis::Mantis),
        Box::new(sourcescan::Sourcescan),
        Box::new(openhack::OpenHack),
        Box::new(surface::Surface),
        Box::new(apitest::ApiTest),
        Box::new(imagescan::Imagescan),
        Box::new(report::Report),
    ]
}

/// A string field of a run request: absent is empty, anything but a string
/// or longer than `max` characters is an error.
pub(crate) fn text_field(request: &Value, name: &str, max: usize) -> Result<String, String> {
    match request.get(name) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) if s.chars().count() <= max => Ok(s.clone()),
        Some(_) => Err(format!("{name} must be text (maximum {max} characters)")),
    }
}

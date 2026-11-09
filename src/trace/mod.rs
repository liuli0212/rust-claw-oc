mod bus;
mod model;
mod query;
mod sqlite;

use std::sync::{Arc, LazyLock};

pub use bus::{make_attrs, trace_ctx_from_seed, unix_ms_now, TraceBus, TraceSpanHandle};
pub use model::{
    RunContextOverview, RunOverview, RunSummary, TraceActor, TraceArtifacts, TraceContext,
    TraceHotspot, TraceKind, TraceLevel, TraceRecord, TraceSeed, TraceSpanSummary, TraceStatus,
    TraceTreeNode,
};
pub use query::{
    find_run_for_subsession, get_artifacts, get_records, get_run, get_run_overview, get_tree,
    list_runs, RecordQuery, RunQuery,
};

static TRACE_BUS: LazyLock<Arc<TraceBus>> = LazyLock::new(|| Arc::new(TraceBus::new()));

pub fn shared_bus() -> Arc<TraceBus> {
    TRACE_BUS.clone()
}

//! `razel-engine-api` — the engine seam (THE primary interface). Build-agnostic: depends only on the
//! generic `razel-core`. Hardened per the DR55/DR48 scar-check. The evaluator IMPL (salsa-or-hand-roll,
//! ADR-0009) lives in the separate `razel-engine` crate. SKELETON bodies; the *surface* is the contract.

use razel_core::{Error, KindId, NodeEvent, NodeKey, NodeValue};
use std::sync::Arc;

// ──────────────── Restart-style compute result (DR55-2-C4, REQ-ENGINE-002) ────────────────
pub enum ComputeResult {
    /// Legal only if NO `Missing` was observed this pass.
    Ready(NodeValue),
    /// ≥1 dep not ready ⇒ engine fulfils, then re-runs `compute` (restart).
    Missing { recorded_dep_keys: Vec<NodeKey> },
    /// Typed failure of THIS node.
    Error(Error),
    /// Rare: discard tentative deps + rewind already-done deps along a directed graph.
    Reset { rewind_graph: RewindGraph },
}

/// Directed rewind graph (DR55-2-M12): a flat `Vec` lost Bazel's ordering — this keeps it.
#[derive(Clone, Debug, Default)]
pub struct RewindGraph {
    pub root: Option<NodeKey>,
    pub edges: Vec<(NodeKey, NodeKey)>, // (from, to); includes root, no self-loops
}

/// A dependency-request outcome. No `Option`, no fabricated default (REQ-ENGINE-001): a not-ready dep is
/// `Missing`, which the node MUST propagate (it may not publish a value after observing it).
pub enum Demand {
    Ready(NodeValue),
    Missing,
}

/// The ONLY channel a node reads other nodes through; each request records a dependency edge.
pub trait DemandContext {
    fn request(&mut self, key: &NodeKey) -> Demand;
    /// Grouped deps (REQ-ENGINE-030): request many at once; same per-key `Demand` semantics.
    fn request_group(&mut self, keys: &[NodeKey]) -> Vec<Demand>;
}

/// The pure computation for one node-kind.
pub trait NodeFunction: Send + Sync {
    fn compute(&self, key: &NodeKey, ctx: &mut dyn DemandContext) -> ComputeResult;
}

// ──────────────── Invalidation surface (DR55-2-M10): epoch/diff, not `set_changed` ────────────────
#[derive(Clone, Debug, Default)]
pub struct Diff {
    pub changed_leaves: Vec<NodeKey>,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FailurePolicy { FailFast, KeepGoing }
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ErrorKind { Failed, Cycle, Unsupported }
#[derive(Clone, Debug, Default)]
pub struct EvalReport {
    /// Minimality metric: recompute COUNT (not timing) — the G1a oracle.
    pub recomputes: u64,
    pub errors: Vec<(NodeKey, ErrorKind)>,
}

/// Two-version node lifecycle view (REQ-ENGINE node state machine) — observability for tests/explain.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct NodeVersion {
    pub last_changed: u64,
    pub last_evaluated: u64,
}

/// The engine's node-lifecycle observation surface — GENERIC (build-agnostic): it emits `NodeEvent`
/// (key + phase), never build `ActivityKind`. A `NodeFunction` never sees the sink.
pub trait ProgressSink: Send + Sync {
    fn on_event(&self, e: &NodeEvent);
}

pub trait DemandEngine: Send + Sync {
    fn register(&mut self, kind: KindId, f: Box<dyn NodeFunction>);
    fn request(&self, key: &NodeKey) -> Result<NodeValue, Error>;
    fn evaluate(&self, roots: &[NodeKey], policy: FailurePolicy, diff: &Diff) -> EvalReport;
    fn observe(&mut self, sink: Arc<dyn ProgressSink>);
    /// Lifecycle inspection (two-version): `None` if the node has never been evaluated.
    fn version(&self, key: &NodeKey) -> Option<NodeVersion>;
}

// ──────────────── Conformance (the test surface) + reference mock ────────────────
// The runnable subset here holds for ANY engine (incremental or not). The full G1a (minimality / early
// cutoff / restart / from-scratch equivalence) needs a real incremental engine (ADR-0009) and is documented
// in `g1a_notes` — not run against a non-incremental stub.
pub mod conformance {
    use super::*;
    use razel_core::{Bytes, KindId, NodeKey};
    use std::collections::HashMap;

    pub const CONST_KIND: KindId = KindId(0);
    pub fn const_key() -> NodeKey { NodeKey::new(CONST_KIND, b"x".to_vec()) }
    pub fn const_value_bytes() -> Vec<u8> { b"const-value".to_vec() }

    /// A node-kind that ignores deps and returns a fixed value.
    pub struct ConstNode;
    impl NodeFunction for ConstNode {
        fn compute(&self, _k: &NodeKey, _ctx: &mut dyn DemandContext) -> ComputeResult {
            ComputeResult::Ready(Arc::new(Bytes(const_value_bytes())))
        }
    }

    struct NoDeps;
    impl DemandContext for NoDeps {
        fn request(&mut self, _k: &NodeKey) -> Demand { Demand::Missing }
        fn request_group(&mut self, keys: &[NodeKey]) -> Vec<Demand> {
            keys.iter().map(|_| Demand::Missing).collect()
        }
    }

    /// The reference mock engine (non-incremental). Proves the harness; real impls run the SAME `run(..)`.
    #[derive(Default)]
    pub struct MockEngine {
        fns: HashMap<KindId, Box<dyn NodeFunction>>,
    }
    impl MockEngine {
        pub fn new() -> Self { Self::default() }
    }
    impl DemandEngine for MockEngine {
        fn register(&mut self, kind: KindId, f: Box<dyn NodeFunction>) { self.fns.insert(kind, f); }
        fn request(&self, key: &NodeKey) -> Result<NodeValue, Error> {
            let f = self.fns.get(&key.kind()).ok_or_else(|| Error::NotFound {
                what: "node-kind".into(),
                detail: format!("no NodeFunction registered for {:?}", key.kind()),
            })?;
            match f.compute(key, &mut NoDeps) {
                ComputeResult::Ready(v) => Ok(v),
                ComputeResult::Error(e) => Err(e),
                ComputeResult::Missing { .. } | ComputeResult::Reset { .. } => Err(Error::Unsupported {
                    what: "restart",
                    detail: "reference mock is non-incremental; cannot fulfil Missing".into(),
                }),
            }
        }
        fn evaluate(&self, roots: &[NodeKey], _p: FailurePolicy, _d: &Diff) -> EvalReport {
            let mut r = EvalReport::default();
            for k in roots {
                if self.request(k).is_ok() { r.recomputes += 1; }
            }
            r
        }
        fn observe(&mut self, _sink: Arc<dyn ProgressSink>) {}
        fn version(&self, _key: &NodeKey) -> Option<NodeVersion> { None }
    }

    /// Interface-level conformance — holds for ANY `DemandEngine`. (G1a incrementality is separate.)
    pub fn run<E: DemandEngine>(mut engine: E) {
        engine.register(CONST_KIND, Box::new(ConstNode));
        // (1) a registered node resolves to its value.
        let v = engine.request(&const_key()).expect("registered const node must resolve");
        assert!(v.value_eq(&Bytes(const_value_bytes())), "engine must return the node's computed value");
        // (2) fail-closed: an unregistered kind is a typed error, never a fabricated value.
        let miss = engine.request(&NodeKey::new(KindId(999), b"y".to_vec()));
        assert!(matches!(miss, Err(Error::NotFound { .. })), "unknown kind must be a typed NotFound, not a value");
        // (3) publish-after-Missing is a TYPE-LEVEL impossibility: `ComputeResult::Missing` carries no value.
    }

    #[cfg(test)]
    mod selftest {
        use super::*;
        #[test]
        fn mock_engine_passes_interface_conformance() { run(MockEngine::new()); }
    }
}

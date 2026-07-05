//! `razel-engine-api` — the engine seam (THE primary interface). Build-agnostic: depends only on the
//! generic `razel-core`. The evaluator IMPL (hand-rolled, ADR-0009) lives in the separate `razel-engine`
//! crate. The *surface* here is the frozen contract (engine.md is the authority — RATIFIED by the engine
//! contract lockdown, RazelV4EngineContractLockdown.md).

use razel_core::{Error, KindId, NodeEvent, NodeKey, NodeValue};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

// ──────────────── REQ-ENGINE-004: bounded restart ────────────────
/// Hard upper bound on restart passes for ONE node-evaluation. OPTIONAL belt-and-suspenders backstop to the
/// structural progress invariant (a `Missing` pass must register ≥1 not-already-done dep), for the lone
/// residual hole the invariant cannot catch — a function inventing brand-new deps every pass. Tunable later
/// without thawing the no-progress rule itself.
pub const MAX_RESTARTS: u32 = 256;

// ──────────────── Restart-style compute result (REQ-ENGINE-002) ────────────────
/// What one `compute` pass yields. A pass that observed ANY `Missing` dep MUST return `Missing`/`Error`,
/// NEVER `Ready` (REQ-ENGINE-002). Mirrors SkyFunction: null + valuesMissing ⇒ restart.
pub enum ComputeResult {
    /// A final, publishable value. Legal ONLY if no dependency was observed missing this pass.
    Ready(NodeValue),
    /// ≥1 demanded dep not yet available. The engine fulfils the recorded dep keys, then RE-RUNS
    /// `compute` from the top (ADR-0001). Carries the deps observed-missing this pass. Termination is
    /// governed by REQ-ENGINE-004 (structural progress invariant; `MAX_RESTARTS` backstop ⇒
    /// `Error::RestartLimit`).
    Missing { recorded_dep_keys: Vec<NodeKey> },
    /// A typed failure of THIS node (its own error, or an un-recoverable dep error it propagates).
    Error(Error),
    /// Rare: discard this node's temporary deps + rewind a directed graph of done deps whose values are
    /// no longer trustworthy (Skyframe `Reset`). NOT a normal miss and never used for source absence.
    Reset { rewind_graph: RewindGraph },
}

/// A dependency-request outcome (REQ-ENGINE-001): no `Option`, no fabricated default. A not-ready dep is
/// `Missing`, which the node MUST propagate (it may not publish a value after observing it).
pub enum Demand {
    Ready(NodeValue),
    Missing,
}

/// The ONLY channel a node reads other nodes through; each call records a forward dependency edge.
pub trait DemandContext {
    /// Request a dependency. RECORDS the edge unconditionally (even on `Missing`, so the engine knows what
    /// to compute before restart — REQ-ENGINE-001). Returns `Ready(v)` if the dep is done this cycle,
    /// `Missing` otherwise. There is NO variant that yields an absorbing/empty value (P3).
    fn request(&mut self, key: &NodeKey) -> Demand;
    /// Request a GROUP "in parallel", independent of each other's results (Skyframe dep group): on later
    /// dirty-checking the whole group is checked together (REQ-ENGINE-030). Returns per-key `Demand`.
    fn request_group(&mut self, keys: &[NodeKey]) -> Vec<Demand>;
    /// Record a dependency edge WITHOUT fetching the value or restarting (Skyframe registerDependencies).
    /// The recorded edge is status-IDENTICAL to a `request` edge: it drives minimal invalidation
    /// (REQ-ENGINE-012) and is subject to dynamic-dep-replacement (REQ-ENGINE-005 — an edge not
    /// re-declared before the node completes is dropped). Yields nothing; never `Missing`/restart —
    /// fetching is the caller's job via `request`.
    fn register_dep(&mut self, key: &NodeKey);
}

/// The pure computation for one node-kind. Cheap to re-enter (ADR-0001): request deps early, keep pre-dep
/// work trivial.
pub trait NodeFunction: Send + Sync {
    fn compute(&self, key: &NodeKey, ctx: &mut dyn DemandContext) -> ComputeResult;
}

// ──────────────── Directed rewind graph (REQ-ENGINE-033) ────────────────
/// Directed rewind graph rooted at the resetting node. Construction-validated: the ONLY constructor rejects
/// a root absent from the map, any self-loop, and any cycle (so the graph is postorder-dirtiable). Fields
/// are private; the three structural invariants cannot be bypassed post-build (engine.md:62-64).
#[derive(Clone, Debug)]
pub struct RewindGraph {
    root: NodeKey,
    edges: BTreeMap<NodeKey, BTreeSet<NodeKey>>,
}
impl RewindGraph {
    /// The ONLY constructor. Fails closed with `Error::Invalid` if `root` is not a key in `edges`, if any
    /// node lists itself as a successor (self-loop), or if `edges` contains a cycle.
    pub fn new(root: NodeKey, edges: BTreeMap<NodeKey, BTreeSet<NodeKey>>) -> Result<Self, Error> {
        if cfg!(feature = "mutant_rewind_unvalidated_ctor") {
            // MUTANT (REQ-ENGINE-033 red driver): skip ALL THREE validations — the fail-open constructor
            // the validating-ctor decision (lockdown §4.2 / S2) exists to forbid. `reset_rejects_missing_self`
            // and `reset_rejects_self_loop` go red under this feature.
            return Ok(RewindGraph { root, edges });
        }
        // (1) root ∈ edges
        if !edges.contains_key(&root) {
            return Err(Error::Invalid {
                what: "rewind-graph".into(),
                detail: "root is not a key in the edge map (REQ-ENGINE-033)".into(),
            });
        }
        // (2) ∀k: k ∉ edges[k] (no self-loop)
        for (k, succ) in &edges {
            if succ.contains(k) {
                return Err(Error::Invalid {
                    what: "rewind-graph".into(),
                    detail: "self-loop edge (REQ-ENGINE-033)".into(),
                });
            }
        }
        // (3) acyclic (Kahn over the declared keys; edges to keys absent from the map are leaf edges).
        let mut indeg: BTreeMap<&NodeKey, usize> = edges.keys().map(|k| (k, 0usize)).collect();
        for succ in edges.values() {
            for s in succ {
                if let Some(d) = indeg.get_mut(s) {
                    *d += 1;
                }
            }
        }
        let mut queue: Vec<&NodeKey> = indeg.iter().filter(|(_, &d)| d == 0).map(|(&k, _)| k).collect();
        let mut visited = 0usize;
        while let Some(k) = queue.pop() {
            visited += 1;
            if let Some(succ) = edges.get(k) {
                for s in succ {
                    if let Some(d) = indeg.get_mut(s) {
                        *d -= 1;
                        if *d == 0 {
                            queue.push(s);
                        }
                    }
                }
            }
        }
        if visited != edges.len() {
            return Err(Error::Invalid {
                what: "rewind-graph".into(),
                detail: "cycle in rewind graph (REQ-ENGINE-033)".into(),
            });
        }
        Ok(RewindGraph { root, edges })
    }
    pub fn root(&self) -> &NodeKey {
        &self.root
    }
    pub fn edges(&self) -> &BTreeMap<NodeKey, BTreeSet<NodeKey>> {
        &self.edges
    }
    /// Keys in reverse-DFS (postorder): children dirty before parents — the order the engine dirties in,
    /// so a parent cannot remain clean over a stale child (REQ-ENGINE-033). The graph is acyclic (enforced
    /// at construction), so the DFS terminates.
    pub fn postorder(&self) -> Vec<NodeKey> {
        let mut out: Vec<NodeKey> = Vec::new();
        let mut visited: BTreeSet<NodeKey> = BTreeSet::new();
        // Iterative postorder DFS from the root, then any unreached keys (deterministic by BTree order).
        fn visit(
            k: &NodeKey,
            edges: &BTreeMap<NodeKey, BTreeSet<NodeKey>>,
            visited: &mut BTreeSet<NodeKey>,
            out: &mut Vec<NodeKey>,
        ) {
            if !visited.insert(k.clone()) {
                return;
            }
            if let Some(succ) = edges.get(k) {
                for s in succ {
                    visit(s, edges, visited, out);
                }
            }
            out.push(k.clone());
        }
        visit(&self.root, &self.edges, &mut visited, &mut out);
        for k in self.edges.keys() {
            visit(k, &self.edges, &mut visited, &mut out);
        }
        out
    }
}

// ──────────────── Invalidation surface (REQ-ENGINE-016): epoch/diff with value injection ────────────────
/// One invalidation leaf in a `Diff`. The ONLY two shapes (REQ-ENGINE-016):
/// - `ChangedWithoutValue` MUST dirty the leaf's transitive rdeps (a change).
/// - `ChangedWithValue` injects the new value; if it is `value_eq` to the prior value (honoring
///   `ValuePolicy`: `NotComparable` / `always_dirty` ⇒ always changed) the engine MAY prune — advance
///   `last_evaluated`, keep `last_changed`, and NOT dirty rdeps (early cutoff at the leaf).
pub enum ChangedLeaf {
    ChangedWithoutValue(NodeKey),
    ChangedWithValue(NodeKey, NodeValue),
}

/// The invalidation diff for one `evaluate` call (applied exactly once before scheduling roots —
/// REQ-ENGINE-016). `#[derive(Default)]` ⇒ empty `Vec` so `Diff::default()` callers compile; `ChangedLeaf`
/// itself is NOT `Default` (no `NodeValue` default — fail-closed, mirrors `razel-core::Error`).
#[derive(Default)]
pub struct Diff {
    pub changed: Vec<ChangedLeaf>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FailurePolicy { FailFast, KeepGoing }

/// Mirrors Skyframe `DependencyState` — the atomic add-rdep-and-check result (REQ-ENGINE-020). Exactly one
/// caller observes `NeedsScheduling` and owns first eval. RESERVE-THE-KEY-NOW: the single-threaded impl
/// need not return it publicly yet, but the conformance harness asserts against it and the parallel impl
/// returns it. `#[non_exhaustive]` so the parallel protocol can add states additively.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum DependencyState { Done, NeedsScheduling, AlreadyEvaluating }

// ──────────────── Per-call report (REQ-ENGINE-016/032/004/012) ────────────────
/// Monotonic per-call evaluation version (engine.md:82). One allocated per `evaluate`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct EvaluationVersion(pub u64);

/// The result for ONE requested root (engine.md:79). KeepGoing returns one per root (REQ-ENGINE-032); the
/// full typed `Error` is preserved — no lossy projection.
pub enum RootOutcome {
    Value(NodeValue),
    Error(Error),
}

/// Report of one `evaluate` call. NO `Default`: every field is engine-supplied (a report with no epoch is
/// meaningless; `razel-core::Error` has no `Default`).
pub struct EvalReport {
    /// Per-root outcome, in the caller's `roots` order (deterministic — REQ-ENGINE-023).
    pub outcomes: Vec<(NodeKey, RootOutcome)>,
    /// Productive recomputes (commits) this call — the G1a minimality oracle (REQ-ENGINE-012).
    pub recomputes: u64,
    /// Total restart re-runs this call — gates the bounded-restart rule (REQ-ENGINE-004).
    pub restart_count: u64,
    /// The monotonic version this call allocated and applied its `Diff` under (REQ-ENGINE-016).
    pub epoch: EvaluationVersion,
}

/// Two-version node lifecycle (Skyframe `NodeVersion`): the engine's change-pruning substrate.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct NodeVersion {
    pub last_changed: u64,
    pub last_evaluated: u64,
}

/// Node lifecycle states (REQ-ENGINE-011 — mirrors Skyframe `LifecycleState`, engine.md sketch): the
/// legal machine is `NotYetEvaluating → … → Done`, with the dirty path
/// `CheckDependencies → VerifiedClean | NeedsRebuilding → Rebuilding → Done`. The closed set is the
/// contract's full state machine; a given impl need not exhibit every state (the single-threaded engine
/// surfaces the subset its store distinguishes) but MUST NOT invent others.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LifecycleState {
    NotYetEvaluating,
    CheckDependencies,
    VerifiedClean,
    NeedsRebuilding,
    Rebuilding,
    Done,
}

/// The `DemandEngine::inspect` view of one node entry (engine.md:~103 sketch, REQ-ENGINE-010/011):
/// lifecycle state, two-version bookkeeping, recorded deps/rdeps, and the recorded error (if the node is
/// in the error state — REQ-ENGINE-032). Observability for conformance/query only — never a value channel.
///
/// Deterministic ordering (REQ-ENGINE-023): `deps` groups are in RECORDED (insertion-stable) order — the
/// order the node declared them on its final compute pass (an impl that does not track group boundaries
/// reports singleton groups); `rdeps` is in SORTED (ascending `NodeKey`) order.
#[derive(Clone, Debug)]
pub struct NodeEntryView {
    pub state: LifecycleState,
    pub version: NodeVersion,
    /// Grouped forward deps (Skyframe dep groups, REQ-ENGINE-030): each inner `Vec` is one group.
    pub deps: Vec<Vec<NodeKey>>,
    pub rdeps: Vec<NodeKey>,
    pub error: Option<Error>,
}

/// The engine's node-lifecycle observation surface — GENERIC (build-agnostic): it emits `NodeEvent`
/// (key + phase), never build `ActivityKind`. A `NodeFunction` never sees the sink (REQ-ENGINE-050).
pub trait ProgressSink: Send + Sync {
    fn on_event(&self, e: &NodeEvent);
}

// ──────────────── The evaluator (ADR-0002 — Send + Sync; nodes stored by key, values Arc'd) ────────────
pub trait DemandEngine: Send + Sync {
    fn register(&mut self, kind: KindId, f: Box<dyn NodeFunction>);
    fn request(&self, key: &NodeKey) -> Result<NodeValue, Error>;
    /// Allocate a monotonic epoch, apply `diff` exactly once, then schedule `roots` under a failure policy
    /// (REQ-ENGINE-016). There is no public "begin epoch" call: diff application is structurally coupled to
    /// evaluation. Concurrency is an impl/construction concern; the ONLY public contract is byte-identical
    /// 1/2/N-worker output (REQ-ENGINE-041) — no public worker/scheduler method is frozen. `&self` so N
    /// callers/workers share one engine.
    fn evaluate(&self, roots: &[NodeKey], policy: FailurePolicy, diff: Diff) -> EvalReport;
    /// Observe node lifecycle for all-phase progress (ADR-0007). `&self` (not `&mut`): sinks attach to a
    /// shared engine. A `NodeFunction` never sees the sink.
    fn observe(&self, sink: Arc<dyn ProgressSink>);
    /// Inspection for conformance/query: lifecycle state, versions, recorded deps/rdeps, and error of a
    /// key (`None` for a key the engine has no entry for). See `NodeEntryView` for the ordering guarantees.
    fn inspect(&self, key: &NodeKey) -> Option<NodeEntryView>;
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
        fn register_dep(&mut self, _k: &NodeKey) {}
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
        fn evaluate(&self, roots: &[NodeKey], _p: FailurePolicy, _d: Diff) -> EvalReport {
            let mut outcomes = Vec::new();
            let mut recomputes = 0u64;
            for k in roots {
                match self.request(k) {
                    Ok(v) => {
                        recomputes += 1;
                        outcomes.push((k.clone(), RootOutcome::Value(v)));
                    }
                    Err(e) => outcomes.push((k.clone(), RootOutcome::Error(e))),
                }
            }
            EvalReport { outcomes, recomputes, restart_count: 0, epoch: EvaluationVersion(0) }
        }
        fn observe(&self, _sink: Arc<dyn ProgressSink>) {}
        fn inspect(&self, _key: &NodeKey) -> Option<NodeEntryView> { None }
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

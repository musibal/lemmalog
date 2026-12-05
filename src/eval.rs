//! The evaluation core: fact store, semiring annotations, stratification,
//! seminaive fixpoint evaluation, and provenance tracking.

use crate::ast::{Clause, ClauseId, CmpOp, Expr, Lit};
use crate::intern::{AggFn, Interner, Term, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::sync::Arc;

/// FxHash (rustc's hasher): a multiply-rotate per word. The engine's maps
/// are keyed by interned symbols, small ints and predicate names it built
/// itself, so SipHash's flooding resistance bought nothing and cost ~8% of
/// the fixpoint. Iteration order of these maps never reaches an answer
/// (it was already random per process under SipHash).
#[derive(Default, Clone, Copy)]
pub struct FxHasher(u64);

impl std::hash::Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            self.add(u64::from_le_bytes(c.try_into().expect("8 bytes")));
        }
        for &b in chunks.remainder() {
            self.add(b as u64);
        }
    }
    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(i as u64)
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(i as u64)
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i)
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64)
    }
    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.add(i as u64)
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

impl FxHasher {
    #[inline]
    fn add(&mut self, w: u64) {
        self.0 = (self.0.rotate_left(5) ^ w).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

pub type FxMap<K, V> = HashMap<K, V, std::hash::BuildHasherDefault<FxHasher>>;

/// Semiring annotation carried by every fact:
/// confidence in [0,1] (product t-norm on joins) and provenance
/// (set of episode/source ids, union on joins).
#[derive(Debug, Clone, PartialEq)]
pub struct Ann {
    pub conf: f64,
    /// Source episodes. Shared, never mutated in place: the join loop
    /// combines annotations once per candidate row, and copying the set
    /// each time was the largest allocation cost of the fixpoint.
    pub prov: Arc<BTreeSet<String>>,
}

/// Set union that shares instead of copying whenever one side already
/// holds the answer (empty side, same set, or subset). Same set as
/// `a ∪ b` in every case; allocation only for a genuinely new set.
fn prov_union(a: &Arc<BTreeSet<String>>, b: &Arc<BTreeSet<String>>) -> Arc<BTreeSet<String>> {
    if Arc::ptr_eq(a, b) || b.is_empty() || (b.len() <= a.len() && b.is_subset(a)) {
        return Arc::clone(a);
    }
    if a.is_empty() || a.is_subset(b) {
        return Arc::clone(b);
    }
    Arc::new(a.union(b).cloned().collect())
}

impl Default for Ann {
    fn default() -> Self {
        Ann::unit()
    }
}

impl Ann {
    pub fn base(conf: f64, prov: impl IntoIterator<Item: Into<String>>) -> Self {
        Ann {
            conf: conf.clamp(0.0, 1.0),
            prov: Arc::new(prov.into_iter().map(Into::into).collect()),
        }
    }

    pub fn unit() -> Self {
        Ann {
            conf: 1.0,
            prov: Arc::default(),
        }
    }

    /// Semiring product: how annotations combine across a rule body.
    pub fn join(&self, other: &Ann) -> Ann {
        Ann {
            conf: (self.conf * other.conf).clamp(0.0, 1.0),
            prov: prov_union(&self.prov, &other.prov),
        }
    }
}

// ------------------------------------------------- annotation polymorphism

/// The structure a fact's annotation lives in. `Ann` -- confidence t-norm x
/// provenance set -- is the default instantiation and the semantics this
/// engine ships with; the parameter is
/// what lets a caller substitute the boolean semiring, a bare provenance set,
/// a salience interval lattice, or a provenance polynomial (Green et al.,
/// PODS 2007) without forking the evaluator.
///
/// ## Laws an implementor must satisfy
///
/// A commutative semiring under `plus`/`times` with identities `zero`/`one`:
///
/// 1. `plus` is associative and commutative, with `zero` as its identity.
/// 2. `times` is associative and commutative, with `one` as its identity.
/// 3. `times` distributes over `plus`.
/// 4. `zero` annihilates `times`.
///
/// and, because this is an incremental fixpoint rather than a one-shot
/// evaluation, two more that a plain semiring does not give you:
///
/// 5. **Monotonicity**: `a <= a.plus(b)` in the semiring's natural order --
///    an annotation may only ever grow as more derivations are found. Free
///    when `plus` is idempotent (i.e. the carrier is a join-semilattice).
/// 6. **Ascending chain condition**: no infinite strictly ascending chain,
///    or the fixpoint has no termination argument.
///
/// The default `Ann` satisfies 1-3, 5 and *not* 4 or 6: `zero` does not
/// annihilate the provenance component (`{} union p == p`), and `max` over
/// `f64` admits the infinite chain 0.9, 0.99, 0.999, ... Neither bites today
/// only because the evaluator never materialises a zero and re-seeds the
/// delta on *fact* novelty rather than on annotation change -- see
/// `emit_head`. A carrier that wants annotation changes to propagate needs
/// law 6 for real.
pub trait Annotation: Clone + std::fmt::Debug + PartialEq + Send + Sync {
    /// Semiring one: the empty body product. Also the annotation at which
    /// program-embedded ground facts are minted.
    fn one() -> Self;

    /// Semiring zero: "no derivation". A literal whose factor is zero prunes.
    fn zero() -> Self;

    /// Semiring product: how annotations combine ACROSS a rule body.
    /// (`Ann::join` today: confidence product t-norm, provenance union.)
    fn times(&self, other: &Self) -> Self;

    /// Semiring sum: how annotations combine when the SAME fact is reached
    /// again by another derivation. (`max` on confidence today.)
    fn plus(&self, other: &Self) -> Self;

    /// Whether this annotation is the semiring zero. Checked at exactly one
    /// site, the negated literal, to decide whether the body prunes.
    ///
    /// The default compares against `zero()`, which is what makes `negate`'s
    /// default reproduce negation-as-absence: pruning is decided here, not by
    /// what `negate` returns, so a carrier that overrides neither still drops a
    /// blocked body exactly as the concrete evaluator did. `PartialEq` is a
    /// supertrait, so this costs nothing. Override it for a carrier whose zero
    /// is a class of values rather than one value.
    fn is_zero(&self) -> bool {
        *self == Self::zero()
    }

    /// Stamp a completed body product with the identity of the derivation
    /// that produced it, immediately before `plus` folds it into the head.
    ///
    /// A derivation is identified by the pair `(clause, body)`. `clause` is a
    /// [`ClauseId`], the clause's *content* identity, and deliberately not the
    /// label `why()` prints: that label is `rule/<head predicate>` for every
    /// unnamed clause, so two clauses of one head are indistinguishable by it.
    /// The content identity also settles negation, which reaches the body
    /// product as a factor but never reaches `body` as a key - two clauses
    /// that differ only in which predicate they negate have different
    /// [`ClauseId`]s and are therefore different derivations.
    ///
    /// The default discards the identity, which is today's behaviour exactly.
    /// It exists because `plus` alone cannot tell "the same derivation found
    /// twice" from "two different derivations": the evaluator fires a rule
    /// once per positive body atom position, so one logical derivation
    /// arrives once per permutation of its body.
    ///
    /// **`body` arrives in FIRING ORDER, and the evaluator will not sort it.**
    /// The delta atom comes first and the remaining body atoms follow in body
    /// order, so the same logical derivation is delivered once per permutation,
    /// each time with a different `body` sequence. A carrier whose reading
    /// counts DISTINCT derivations must therefore **sort `body` itself** before
    /// fingerprinting it, together with `clause`. Keying on the slice as received
    /// counts one derivation once per permutation, which silently turns any
    /// average over derivations into a permutation-weighted one. Sorting is the
    /// carrier's obligation because it is the carrier that knows whether it
    /// needs the identity at all, and the default does not.
    fn derive(self, _clause: ClauseId, _body: &[Key]) -> Self {
        self
    }

    /// Whether `derive` records anything. `false` (matching the identity
    /// default) lets `emit_head` skip the O(clause) content hash it would
    /// otherwise pay on every single emission. Any carrier that overrides
    /// `derive` to record must override this to `true`.
    fn derives() -> bool {
        false
    }

    /// The factor a negated literal contributes. `found` is the annotation of
    /// the matching fact, or `None` when the relation has no match.
    ///
    /// The default is negation-as-absence, today's semantics exactly: a match
    /// yields `zero()` and prunes the body, an absence yields `one()` and
    /// multiplies away. This is the only hook that can change which facts
    /// exist, which is why it is a trait method and not a post-pass.
    fn negate(found: Option<&Self>) -> Self {
        match found {
            Some(_) => Self::zero(),
            None => Self::one(),
        }
    }

    /// The annotation of an aggregate head, folded over the annotations of
    /// the rows in its group. `fns` is the head's aggregate positions in the
    /// order they appear in the head, so a carrier can fold `count`
    /// differently from `sum`: a count is right or wrong as a whole, where a
    /// sum is only as wrong as the rows it adds up. Without them a carrier
    /// sees one undifferentiated group of rows and has to guess.
    ///
    /// The default mints at `one()` -- today's behaviour, and the reason an
    /// aggregate head currently launders every input confidence to 1.0.
    fn aggregate<'a>(_fns: &[AggFn], _rows: impl Iterator<Item = &'a Self>) -> Self
    where
        Self: 'a,
    {
        Self::one()
    }

    /// How this annotation prints inside a `why()` proof tree. Rendering is
    /// part of the annotation's contract rather than hard-coded in the
    /// evaluator: only the carrier knows what its own payload means.
    fn render(&self) -> String {
        format!("{self:?}")
    }
}

/// A read-time interpretation of an annotation: evaluate the accumulated
/// annotation in some target structure (Green et al. PODS 2007 §4, where a
/// provenance polynomial is specialised by a semiring homomorphism).
///
/// Deliberately a SEPARATE trait from [`Annotation`]: the evaluator never
/// calls it. That is the whole point. `Annotation` is what must be lawful
/// because the fixpoint folds it; `Interpret` is free to be something the
/// fixpoint could not have folded -- an arithmetic mean, a median, a count,
/// a rendered proof term -- because it runs once, at read time, over a
/// finished annotation. A semantics whose final value is not associative
/// lives here, and the carrier it is read out of stays a lawful semiring.
pub trait Interpret<V>: Annotation {
    fn interpret(&self) -> V;
}

impl Annotation for Ann {
    fn one() -> Self {
        Ann::unit()
    }

    fn zero() -> Self {
        Ann {
            conf: 0.0,
            prov: Arc::default(),
        }
    }

    fn times(&self, other: &Self) -> Self {
        self.join(other)
    }

    fn plus(&self, other: &Self) -> Self {
        Ann {
            conf: self.conf.max(other.conf),
            prov: prov_union(&self.prov, &other.prov),
        }
    }

    fn is_zero(&self) -> bool {
        self.conf == 0.0
    }

    fn render(&self) -> String {
        let prov: Vec<&String> = self.prov.iter().collect();
        format!("(conf {:.3}, prov {prov:?})", self.conf)
    }
}

/// Today's reading: the confidence component, straight out.
impl Interpret<f64> for Ann {
    fn interpret(&self) -> f64 {
        self.conf
    }
}

pub type Key = (String, Vec<Value>);

/// One event in the streaming change feed. Downstream projections (e.g. a
/// vector index or a UI) subscribe via `changes_since`: additions cover
/// every new fact, `Retracted` marks explicit EDB removals, and `Cleared`
/// marks a derived relation that was wholesale rebuilt (scoped/program
/// recompute) — the signal to re-sync that predicate from scratch.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Added(u64, Key),
    Retracted(u64, Key),
    Cleared(u64, String),
}

impl Change {
    pub fn epoch(&self) -> u64 {
        match self {
            Change::Added(e, _) | Change::Retracted(e, _) | Change::Cleared(e, _) => *e,
        }
    }
}

/// How one derived fact was produced.
#[derive(Debug, Clone, PartialEq)]
pub enum Support {
    /// Asserted directly (EDB).
    Base,
    /// Derived by rule `rule` from body facts `body`.
    Rule { rule: String, body: Vec<Key> },
}

#[derive(Debug, Clone)]
pub struct StoredFact<A = Ann> {
    pub ann: A,
    pub supports: Vec<Support>,
}

#[derive(Debug, Clone)]
pub struct Row<A = Ann> {
    pub key: Vec<Value>,
    pub fact: StoredFact<A>,
}

/// A predicate's tuple set: rows in insertion order, with a key map for
/// dedup and lazy per-position secondary indexes whose lookups return row
/// ids (cheap) instead of cloned keys.
#[derive(Debug, Clone)]
pub struct Relation<A = Ann> {
    pub rows: Vec<Row<A>>,
    by_key: FxMap<Vec<Value>, usize>,
    /// position -> value -> row ids
    idx: FxMap<usize, FxMap<Value, Vec<usize>>>,
    /// Facts added since the last completed `run()` (epoch delta).
    pub pending: BTreeSet<Vec<Value>>,
    /// Bumped by every row mutation (insert, annotation merge, remove,
    /// clear): readers that cache something built from the rows compare
    /// versions instead of contents.
    version: u64,
}

/// Provenance witnesses per fact are capped: `why()` needs one derivation,
/// not the (possibly exponentially many) paths; uncapped supports made
/// duplicate emissions quadratic in memory and scan time.
pub const SUPPORT_CAP: usize = 4;

impl<A> Default for Relation<A> {
    fn default() -> Self {
        Relation {
            rows: Vec::new(),
            by_key: FxMap::default(),
            idx: FxMap::default(),
            pending: BTreeSet::new(),
            version: 0,
        }
    }
}

impl<A: Annotation> Relation<A> {
    /// Insert or merge. Returns true if the fact is new.
    fn insert(&mut self, args: Vec<Value>, f: StoredFact<A>) -> bool {
        if let Some(&id) = self.by_key.get(&args) {
            let existing = &mut self.rows[id].fact;
            // lattice-merge annotations: the semiring sum
            let merged = existing.ann.plus(&f.ann);
            let mut changed = merged != existing.ann;
            existing.ann = merged;
            if existing.supports.len() < SUPPORT_CAP {
                for s in f.supports {
                    if existing.supports.len() >= SUPPORT_CAP {
                        break;
                    }
                    if !existing.supports.contains(&s) {
                        existing.supports.push(s);
                        changed = true;
                    }
                }
            }
            // an identical re-derivation is not a change: the version keys
            // reader caches, and every MCP call runs the engine
            self.version += changed as u64;
            false
        } else {
            self.version += 1;
            let id = self.rows.len();
            self.index_row(id, &args);
            self.by_key.insert(args.clone(), id);
            self.rows.push(Row { key: args, fact: f });
            let key = self.rows[id].key.clone();
            self.pending.insert(key);
            true
        }
    }

    fn remove(&mut self, args: &[Value]) -> bool {
        let Some(&id) = self.by_key.get(args) else {
            return false;
        };
        self.version += 1;
        let last = self.rows.len() - 1;
        self.unindex_row(id);
        self.by_key.remove(args);
        if id != last {
            // swap_remove moves the LAST row into the hole; its key map
            // and index entries must follow it. (swap_remove itself
            // returns the removed row, not the relocated one.)
            let last_key = self.rows[last].key.clone();
            self.unindex_row(last);
            self.rows.swap_remove(id); // last row is now at `id`
            self.by_key.insert(last_key, id);
            let relocated_key = self.rows[id].key.clone();
            self.index_row(id, &relocated_key);
        } else {
            self.rows.pop();
        }
        true
    }

    fn index_row(&mut self, id: usize, key: &[Value]) {
        for (pos, v) in key.iter().enumerate() {
            self.idx
                .entry(pos)
                .or_default()
                .entry(*v)
                .or_default()
                .push(id);
        }
    }

    fn unindex_row(&mut self, id: usize) {
        let key = self.rows[id].key.clone();
        for (pos, v) in key.iter().enumerate() {
            if let Some(bucket) = self.idx.get_mut(&pos).and_then(|m| m.get_mut(v)) {
                bucket.retain(|&i| i != id);
            }
        }
    }

    /// Clear all contents (scoped recompute).
    fn clear(&mut self) {
        self.version += 1;
        self.rows.clear();
        self.by_key.clear();
        self.idx.clear();
        self.pending.clear();
    }

    /// Candidate row ids for a pattern given pre-resolved bound positions.
    /// Uses the bound position with the smallest bucket; falls back to a
    /// full scan when nothing is bound. Indexes are maintained eagerly on
    /// insert/remove, so this needs only `&self`.
    pub fn lookup(&self, bound: &[Option<Value>]) -> Vec<usize> {
        let mut best: Option<(usize, usize)> = None; // (size, pos)
        for (pos, b) in bound.iter().enumerate() {
            if let Some(v) = b {
                let size = self
                    .idx
                    .get(&pos)
                    .and_then(|m| m.get(v))
                    .map(|s| s.len())
                    .unwrap_or(0);
                if size == 0 {
                    return Vec::new(); // bound to a value with no facts
                }
                if best.map(|(s, _)| size < s).unwrap_or(true) {
                    best = Some((size, pos));
                }
            }
        }
        match best {
            Some((_, pos)) => {
                let v = bound[pos].unwrap();
                self.idx[&pos][&v]
                    .iter()
                    .copied()
                    .filter(|&id| {
                        bound
                            .iter()
                            .zip(&self.rows[id].key)
                            .all(|(b, v)| b.as_ref().map(|bv| bv == v).unwrap_or(true))
                    })
                    .collect()
            }
            None => (0..self.rows.len()).collect(),
        }
    }

    /// If the fact exists, merge annotations and record the support while
    /// under the witness cap; returns true (existing) either way.
    pub fn merge_ann(&mut self, args: &[Value], ann: &A, support: Support) -> bool {
        if let Some(&id) = self.by_key.get(args) {
            let existing = &mut self.rows[id].fact;
            let merged = existing.ann.plus(ann);
            let mut changed = merged != existing.ann;
            existing.ann = merged;
            if existing.supports.len() < SUPPORT_CAP && !existing.supports.contains(&support) {
                existing.supports.push(support);
                changed = true;
            }
            self.version += changed as u64;
            true
        } else {
            false
        }
    }

    pub fn get(&self, args: &[Value]) -> Option<&StoredFact<A>> {
        self.by_key.get(args).map(|&id| &self.rows[id].fact)
    }

    pub fn contains(&self, args: &[Value]) -> bool {
        self.by_key.contains_key(args)
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether the relation holds no rows.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

// ------------------------------------------------------------- environment

#[derive(Debug, Clone)]
/// Backtracking environment with an undo trail (WAM-style): bindings are
/// recorded so a join can undo them on backtrack instead of cloning the
/// whole environment per candidate.
struct Env<A> {
    map: FxMap<String, Value>,
    ann: A,
    body_keys: Vec<Key>,
    trail: Vec<(String, Option<Value>)>,
}

/// A backtrack point: trail length, body-key length, annotation snapshot.
#[derive(Clone)]
struct Mark<A> {
    trail: usize,
    body: usize,
    ann: A,
}

impl<A: Annotation> Env<A> {
    fn new() -> Self {
        Env {
            map: FxMap::default(),
            ann: A::one(),
            body_keys: Vec::new(),
            trail: Vec::new(),
        }
    }

    fn bind(&mut self, v: &str, val: Value) {
        let prev = self.map.get(v).copied();
        if prev == Some(val) {
            // already bound to this value: no trail churn, no allocation
            return;
        }
        let owned = v.to_string();
        self.trail.push((owned.clone(), prev));
        self.map.insert(owned, val);
    }

    fn mark(&self) -> Mark<A> {
        Mark {
            trail: self.trail.len(),
            body: self.body_keys.len(),
            ann: self.ann.clone(),
        }
    }

    fn undo(&mut self, m: &Mark<A>) {
        while self.trail.len() > m.trail {
            let (v, old) = self.trail.pop().unwrap();
            match old {
                Some(prev) => {
                    self.map.insert(v, prev);
                }
                None => {
                    self.map.remove(&v);
                }
            }
        }
        self.body_keys.truncate(m.body);
        self.ann = m.ann.clone();
    }

    fn lookup(&self, t: &Term) -> Option<Value> {
        match t {
            Term::Var(v) => self.map.get(v).copied(),
            _ => None,
        }
    }
}

pub struct Engine<A = Ann> {
    pub interner: Interner,
    pub relations: FxMap<String, Relation<A>>,
    /// Worker threads for solving rules that do not read their own stratum
    /// (`LEMMALOG_THREADS`, default: every core; 1 = fully sequential).
    pub solver_threads: usize,
    /// Fewest delta keys in one iteration worth starting threads for
    /// (`LEMMALOG_PAR_MIN`, default 512).
    pub par_min: usize,
    pub clauses: Vec<Clause>,
    pub now: i64,
    /// Facts derived by the most recent ask_deep (demand-slice size).
    pub last_demand_facts: usize,
    /// Facts the most recent `hypothetical` would have added.
    pub last_hypothetical_facts: usize,
    /// Append-only log of newly created facts: (epoch, key). Backs
    /// `changes_from` for context assembly ("what changed in memory").
    pub change_log: Vec<(u64, Key)>,
    /// Full change feed (adds, retractions, clears) for streaming
    /// projections.
    pub feed: Vec<Change>,
    /// Rule registry: (batch id, source, clause range end).
    pub rule_batches: Vec<(String, String, usize)>,
    /// Monotonic batch id source: `rule_batches.len()` would collide
    /// after an uninstall + install in one session (two live batches
    /// sharing an id makes `uninstall` target the wrong one).
    pub batch_counter: usize,
    /// Set when the program changed since the last run; the next `run()`
    /// clears and rebuilds every derived relation (backfill).
    pub program_dirty: bool,
    /// Predicates that have EVER had a defining rule: an over-approximation
    /// used to clear orphaned derivations after `uninstall`.
    pub(crate) ever_derived: BTreeSet<String>,
    /// change_log length at the end of the last completed `run()`: the
    /// additions-since window used to detect growth of negated predicates.
    last_run_log_len: usize,
    epoch: u64,
    /// Predicates retracted since the last `run()`; triggers a scoped
    /// recompute of their transitive dependents.
    retracted: BTreeSet<String>,
    /// `change_log` and `feed` keep about this many entries: past twice the
    /// cap the oldest whole epochs are dropped. Unbounded, every full
    /// recompute re-logged the whole derived store (~8M events, most of an
    /// 8 GB RSS on the live server). `LEMMALOG_LOG_CAP`, default 100k.
    pub log_cap: usize,
    /// Entries ever dropped from `change_log`, so counts across a
    /// compaction stay exact (`hypothetical`).
    log_dropped: usize,
    /// Oldest epoch still complete in `feed`; see `feed_floor`.
    feed_floor: u64,
}

#[derive(Debug)]
pub struct StratError(pub String);
impl std::fmt::Display for StratError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "stratification error: {}", self.0)
    }
}
impl std::error::Error for StratError {}

/// One aggregate fold's groups: group key -> (the rows' aggregated columns,
/// those same rows' annotations, in the same order).
type AggGroups<A> = BTreeMap<Vec<Value>, (Vec<Vec<Value>>, Vec<A>)>;

impl Engine<Ann> {
    /// The default engine: confidence t-norm x provenance set.
    ///
    /// Deliberately NOT on the generic impl. A struct's default type
    /// parameter is not applied in expression position, so a generic
    /// `new()` turns every bare `let e = Engine::new();` into an inference
    /// error. Keeping the constructor concrete keeps every existing caller
    /// compiling untouched; a different annotation is built with
    /// `Engine::<T>::default()`.
    pub fn new() -> Self {
        Self::default()
    }
}

impl<A: Annotation> Default for Engine<A> {
    fn default() -> Self {
        Engine {
            interner: Interner::new(),
            relations: FxMap::default(),
            solver_threads: worker_threads(),
            par_min: std::env::var("LEMMALOG_PAR_MIN")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(512),
            clauses: Vec::new(),
            now: 0,
            last_demand_facts: 0,
            last_hypothetical_facts: 0,
            change_log: Vec::new(),
            feed: Vec::new(),
            rule_batches: Vec::new(),
            batch_counter: 0,
            program_dirty: true,
            ever_derived: BTreeSet::new(),
            last_run_log_len: 0,
            epoch: 0,
            retracted: BTreeSet::new(),
            log_cap: std::env::var("LEMMALOG_LOG_CAP")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(100_000),
            log_dropped: 0,
            feed_floor: 0,
        }
    }
}

impl<A: Annotation> Engine<A> {
    // ------------------------------------------------------------- EDB API

    /// Assert a base fact with confidence and provenance.
    pub fn declare(&mut self, pred: &str, args: &[Value], ann: A) -> bool {
        let rel = self.relations.entry(pred.to_string()).or_default();
        let is_new = rel.insert(
            args.to_vec(),
            StoredFact {
                ann,
                supports: vec![Support::Base],
            },
        );
        if is_new {
            let key = (pred.to_string(), args.to_vec());
            self.feed.push(Change::Added(self.epoch, key.clone()));
            self.change_log.push((self.epoch, key));
        }
        is_new
    }

    /// Hypothetical evaluation: assert `extra` base facts, run to
    /// fixpoint, answer `goal`, then restore the store byte-identically —
    /// the "what follows if we assume X?" lookahead primitive (design
    /// §4.5). `last_hypothetical_facts` reports how many facts the
    /// assumption would have added.
    pub fn hypothetical(
        &mut self,
        extra: &[(&str, &[Value])],
        goal: &str,
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        // validate the goal before touching anything
        let prog = crate::ast::parse_program(&format!("{goal}."))?;
        if prog.len() != 1 || !prog[0].is_fact {
            return Err(crate::ast::ParseError(format!(
                "hypothetical: expected a single atom, got {goal:?}"
            ))
            .into());
        }
        let backup_relations = self.relations.clone();
        let backup_log = self.change_log.clone();
        let backup_feed = self.feed.clone();
        let backup_retracted = self.retracted.clone();
        let backup_dirty = self.program_dirty;
        let backup_log_len = self.last_run_log_len;
        let backup_epoch = self.epoch;
        let log_mark = self.change_log.len() + self.log_dropped;
        let backup_dropped = self.log_dropped;
        let backup_floor = self.feed_floor;

        for (pred, args) in extra {
            self.declare(pred, args, A::one());
        }
        self.run();
        self.last_hypothetical_facts = self.change_log.len() + self.log_dropped - log_mark;
        let rows = self.ask(goal)?;

        self.relations = backup_relations;
        self.change_log = backup_log;
        self.feed = backup_feed;
        self.retracted = backup_retracted;
        self.program_dirty = backup_dirty;
        self.last_run_log_len = backup_log_len;
        self.epoch = backup_epoch;
        self.log_dropped = backup_dropped;
        self.feed_floor = backup_floor;
        Ok(rows)
    }

    /// Facts created in the given epoch or later (inclusive): the window a
    /// turn's assertions and derivations are logged under, since the epoch
    /// counter only advances at the end of `run()`.
    pub fn changes_from(&self, epoch: u64) -> Vec<Key> {
        self.change_log
            .iter()
            .filter(|(e, _)| *e >= epoch)
            .map(|(_, k)| k.clone())
            .collect()
    }

    pub fn sym(&mut self, s: &str) -> Value {
        Value::Sym(self.interner.intern(s))
    }

    /// Retract a base (EDB) fact. Used for supersession when the old tuple
    /// must be replaced (e.g. re-asserting an edge with a closed `valid_to`).
    /// The next `run()` recomputes only the transitive dependents of the
    /// retracted predicate (scoped negative delta); unrelated derived
    /// relations keep their incrementality.
    pub fn retract(&mut self, pred: &str, args: &[Value]) -> bool {
        if let Some(rel) = self.relations.get_mut(pred) {
            let existed = rel.remove(args);
            rel.pending.remove(args);
            if existed {
                self.feed.push(Change::Retracted(
                    self.epoch,
                    (pred.to_string(), args.to_vec()),
                ));
                self.retracted.insert(pred.to_string());
            }
            existed
        } else {
            false
        }
    }

    /// The streaming change feed: all events logged at or after the given
    /// checkpoint epoch. Events asserted between runs are stamped with the
    /// current epoch (the counter only advances at the end of `run()`), so
    /// checkpoint at `epoch()` right after a run and everything from the
    /// next turn's window arrives — additions, retractions, and wholesale
    /// clears — exactly what an external projection needs to stay in sync.
    ///
    /// Only epochs at or after `feed_floor()` are still complete: a
    /// subscriber whose checkpoint is older must resync from scratch.
    pub fn changes_since(&self, epoch: u64) -> Vec<Change> {
        self.feed
            .iter()
            .filter(|c| c.epoch() >= epoch)
            .cloned()
            .collect()
    }

    /// Oldest epoch whose events are all still in the feed.
    pub fn feed_floor(&self) -> u64 {
        self.feed_floor
    }

    /// Drop the oldest whole epochs once a log passes twice `log_cap`,
    /// keeping at most `log_cap` entries but never cutting into the newest
    /// epoch (the window `changes_from` and the next run read).
    fn compact_logs(&mut self) {
        fn cut_point<T>(log: &[T], cap: usize, epoch_of: impl Fn(&T) -> u64) -> Option<(usize, u64)> {
            let cap = cap.max(1);
            if log.len() <= cap.saturating_mul(2) {
                return None;
            }
            let newest = epoch_of(log.last()?);
            let floor = (epoch_of(&log[log.len() - cap]) + 1).min(newest);
            let cut = log.partition_point(|x| epoch_of(x) < floor);
            (cut > 0).then_some((cut, floor))
        }
        if let Some((cut, _)) = cut_point(&self.change_log, self.log_cap, |x| x.0) {
            self.change_log.drain(..cut);
            self.log_dropped += cut;
            self.last_run_log_len = self.last_run_log_len.saturating_sub(cut);
        }
        if let Some((cut, floor)) = cut_point(&self.feed, self.log_cap, Change::epoch) {
            self.feed.drain(..cut);
            self.feed_floor = floor;
        }
    }

    pub fn set_now(&mut self, now: i64) {
        self.now = now;
    }

    /// Force a full re-derivation on the next `run()`.
    ///
    /// Seminaive evaluation fires a rule only for facts in the epoch delta,
    /// so moving `now` alone never re-fires `now(T)` rules over facts that
    /// are already resident: a temporal view like
    /// `current(E,R,O) :- edge(E,R,O,VF,VT,_), now(T), VF =< T, T < VT.`
    /// keeps answering as of the clock that was set when each edge arrived.
    /// Callers that advance the clock and need the view to follow must
    /// invalidate first. Cost is a full recompute, so this belongs on paths
    /// that run once per agent turn — reads, clock syncs, and the MCP
    /// `observe` handler. Never call it inside a bulk replay loop
    /// (`lemmalog-bench` ingest): one recompute per episode is quadratic in
    /// corpus size, and a replay that feeds timestamps in order does not
    /// need it.
    pub fn invalidate_derived(&mut self) {
        self.program_dirty = true;
    }

    /// Whether advancing the clock from `old` to `new` leaves every derived
    /// relation unchanged, letting the caller set `now` and skip the full
    /// recompute that `invalidate_derived` forces.
    ///
    /// Sound by conservatism, in two steps. First, every clause that binds
    /// `now` must use the clock *only* in comparisons against a variable
    /// bound to an `edge` valid-from/valid-to — the shape of `current/3`
    /// and of the `uso_relacion` projection. Such a comparison flips exactly
    /// when the clock passes that edge timestamp. Any other use forfeits the
    /// fast path: comparing the clock against a literal constant, or against
    /// a timestamp carried by some other predicate, flips at an instant no
    /// scan of `edge` can see, and arithmetic on the clock (`T - VF > D`) or
    /// projecting it into the head can change on *any* advance. Second, no
    /// edge valid-from/valid-to may lie in the half-open `(old, new]`: those
    /// are precisely the instants at which a recognised comparison flips.
    ///
    /// Unknown shapes therefore cost a recompute, never a stale answer.
    pub fn clock_advance_is_inert(&self, old: i64, new: i64) -> bool {
        if !self.clauses.iter().all(clock_use_is_edge_bounded) {
            return false;
        }
        let Some(rel) = self.relations.get("edge") else {
            return true;
        };
        !rel.rows.iter().any(|row| {
            row.key
                .iter()
                .skip(EDGE_VALID_FROM)
                .take(2)
                .filter_map(|v| v.as_int())
                .any(|t| t > old && t <= new)
        })
    }

    // ----------------------------------------------------------- stratify

    /// Stratum assignment: depth(p) = max over rules defining p of
    ///   depth(q)        for positive dependencies, and
    ///   depth(q) + 1    for negated dependencies.
    /// Rejects programs where a negative edge lies on a dependency cycle.
    pub fn strata(&self) -> Result<Vec<Vec<usize>>, StratError> {
        let mut defines: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, c) in self.clauses.iter().enumerate() {
            if !c.is_fact {
                defines.entry(c.head.pred.as_str()).or_default().push(i);
            }
        }
        // dependency graph over IDB predicates (head -> body dep)
        let mut deps: HashMap<&str, Vec<(&str, bool)>> = HashMap::new();
        for c in &self.clauses {
            if c.is_fact {
                continue;
            }
            for lit in &c.body {
                let (neg, dep) = match lit {
                    Lit::Neg(a) => (true, a.pred.as_str()),
                    Lit::Pos(a) => (false, a.pred.as_str()),
                    Lit::Cmp(..) | Lit::Now(_) => continue,
                };
                if defines.contains_key(dep) {
                    deps.entry(c.head.pred.as_str())
                        .or_default()
                        .push((dep, neg));
                }
            }
        }
        // negation-cycle check: for every negated edge h -> b, b must not
        // reach h through the dependency graph
        for (h, edges) in &deps {
            for (b, neg) in edges {
                if *neg && reaches(&deps, b, h) {
                    return Err(StratError(format!(
                        "unstratifiable: negation of {b} in a dependency cycle with {h}"
                    )));
                }
            }
        }
        // aggregates must not be read by their own bodies (recursively):
        // folding requires the body to be complete first
        let agg_heads: BTreeSet<&str> = self
            .clauses
            .iter()
            .filter(|c| !c.is_fact && Self::is_agg_clause(c))
            .map(|c| c.head.pred.as_str())
            .collect();
        for c in &self.clauses {
            if c.is_fact || !Self::is_agg_clause(c) {
                continue;
            }
            for lit in &c.body {
                if let Lit::Pos(a) | Lit::Neg(a) = lit {
                    if a.pred == c.head.pred || reaches(&deps, &a.pred, &c.head.pred) {
                        return Err(StratError(format!(
                            "aggregation over recursive dependency: {} reads {}",
                            c.head.pred, a.pred
                        )));
                    }
                }
            }
        }
        // mixed definition: a predicate defined by aggregation clauses may
        // not also have ordinary defining clauses (fold/merge semantics
        // would collide)
        for c in &self.clauses {
            if c.is_fact {
                continue;
            }
            if !Self::is_agg_clause(c) && agg_heads.contains(c.head.pred.as_str()) {
                return Err(StratError(format!(
                    "mixed definition: {} is aggregated in one clause and ordinary in another",
                    c.head.pred
                )));
            }
        }
        // stratification by SCC condensation: predicates in the same
        // strongly-connected component (mutual/self recursion) share a
        // stratum; every cross-SCC dependency is strictly ordered, so a
        // scoped recompute can clear and rebuild level by level with
        // same-pass reader propagation (no extra full-rebuild rounds)
        let idb_list: Vec<&str> = defines.keys().copied().collect();
        let index_of: HashMap<&str, usize> =
            idb_list.iter().enumerate().map(|(i, p)| (*p, i)).collect();
        let n = idb_list.len();
        // Tarjan SCC over head -> dep edges
        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (h, edges) in &deps {
            if let Some(&hi) = index_of.get(*h) {
                for (d, _) in edges {
                    if let Some(&di) = index_of.get(*d) {
                        adj[hi].push(di);
                    }
                }
            }
        }
        let mut scc_of: Vec<usize> = vec![usize::MAX; n];
        let mut low = vec![0usize; n];
        let mut disc = vec![0usize; n];
        let mut on_stack = vec![false; n];
        let mut stack: Vec<usize> = Vec::new();
        let mut next_disc = 1usize;
        let mut scc_count = 0usize;
        for start_node in 0..n {
            if disc[start_node] != 0 {
                continue;
            }
            // iterative Tarjan
            let mut call: Vec<(usize, usize)> = vec![(start_node, 0)];
            while let Some((v, ai)) = call.pop() {
                if ai == 0 {
                    disc[v] = next_disc;
                    low[v] = next_disc;
                    next_disc += 1;
                    stack.push(v);
                    on_stack[v] = true;
                }
                let mut recursed = false;
                for (i, &w) in adj[v].iter().enumerate().skip(ai) {
                    if disc[w] == 0 {
                        call.push((v, i + 1));
                        call.push((w, 0));
                        recursed = true;
                        break;
                    } else if on_stack[w] {
                        low[v] = low[v].min(disc[w]);
                    }
                }
                if recursed {
                    continue;
                }
                if low[v] == disc[v] {
                    loop {
                        let w = stack.pop().unwrap();
                        on_stack[w] = false;
                        scc_of[w] = scc_count;
                        if w == v {
                            break;
                        }
                    }
                    scc_count += 1;
                }
                if let Some(&(parent, _)) = call.last() {
                    low[parent] = low[parent].min(low[v]);
                }
            }
        }
        // condensation: longest-path level per SCC (Tarjan pops SCCs in
        // reverse topological order w.r.t. head->dep edges, i.e. dependents
        // first; process in pop order to propagate levels)
        let mut scc_level = vec![0u32; scc_count];
        for v in 0..n {
            // process in Tarjan pop order: scc ids increase along pops
            let _ = v;
        }
        // edges between SCCs: level[scc_head] >= level[scc_dep] + 1
        // iterate to fixpoint over condensation edges (small graphs)
        let mut cond_edges: Vec<(usize, usize)> = Vec::new();
        for (h, edges) in &deps {
            if let Some(&hi) = index_of.get(*h) {
                for (d, _) in edges {
                    if let Some(&di) = index_of.get(*d) {
                        if scc_of[hi] != scc_of[di] {
                            cond_edges.push((scc_of[hi], scc_of[di]));
                        }
                    }
                }
            }
        }
        loop {
            let mut changed = false;
            for (hs, ds) in &cond_edges {
                if scc_level[*hs] < scc_level[*ds] + 1 {
                    scc_level[*hs] = scc_level[*ds] + 1;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let mut depth: HashMap<String, u32> = HashMap::new();
        for (i, p) in idb_list.iter().enumerate() {
            depth.insert(p.to_string(), scc_level[scc_of[i]]);
        }

        // A clause installed twice (same name, head and body) derives exactly
        // the same rows under set semantics, so evaluating it again only
        // burns time: the live store carried `current_canon` four times and
        // `same_as`/`maps_to` three times. The content hash finds candidates;
        // full structural equality decides, so a hash collision can never
        // drop a different rule.
        let mut seen: HashMap<crate::ast::ClauseId, Vec<usize>> = HashMap::new();
        let mut strata: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
        for (i, c) in self.clauses.iter().enumerate() {
            if c.is_fact {
                continue;
            }
            let twins = seen.entry(c.id()).or_default();
            if twins.iter().any(|&j| self.clauses[j] == *c) {
                continue;
            }
            twins.push(i);
            let d = depth[&c.head.pred];
            strata.entry(d).or_default().push(i);
        }
        Ok(strata.into_values().collect())
    }

    // -------------------------------------------------------------- fixpoint

    /// Run (or incrementally re-run) the program. Returns the number of new
    /// facts derived this epoch. Pending deltas are consumed: a subsequent
    /// `run()` with no new assertions derives nothing.
    pub fn run(&mut self) -> usize {
        // ponytail: opt-in profiling via env; zero cost when unset
        let prof = std::env::var("LEMMALOG_PROFILE_RUN").is_ok();
        let t_run = std::time::Instant::now();
        let strata_pre = self.strata().ok();
        if prof {
            eprintln!(
                "[prof] run strata#1 {:.0}ms",
                t_run.elapsed().as_secs_f64() * 1000.0
            );
        }
        // A full recompute clears every derived relation and rebuilds the
        // strata in order, exactly like a cold load: each reader runs after
        // all its negated inputs are complete and every aggregate folds over
        // a finished body, so the invalidation passes below have nothing
        // stale to find (the oracle confirms byte-identical results).
        let from_scratch = self.program_dirty && strata_pre.is_some();
        if self.program_dirty {
            if let Some(s) = &strata_pre {
                let t0 = std::time::Instant::now();
                self.program_recompute(s);
                if prof {
                    eprintln!(
                        "[prof] run program_recompute {:.0}ms",
                        t0.elapsed().as_secs_f64() * 1000.0
                    );
                }
            }
        }
        // program-embedded facts
        let fact_clauses: Vec<Clause> =
            self.clauses.iter().filter(|c| c.is_fact).cloned().collect();
        let t0 = std::time::Instant::now();
        for c in &fact_clauses {
            if let Some(args) = self.ground_args(&c.head.args) {
                self.declare(&c.head.pred, &args, A::one());
            }
        }
        if prof {
            eprintln!(
                "[prof] run ground_program_facts {:.0}ms",
                t0.elapsed().as_secs_f64() * 1000.0
            );
        }

        let strata = match self.strata() {
            Ok(s) => s,
            Err(_) => return 0, // use check_program to surface the error
        };
        if prof {
            eprintln!(
                "[prof] run strata#2 {:.0}ms",
                t_run.elapsed().as_secs_f64() * 1000.0
            );
        }
        // main evaluation: strata in order (negated predicates are always
        // lower-stratum or EDB, so within-run negation reads are complete)
        let mut derived = 0;
        for stratum in &strata {
            let t0 = std::time::Instant::now();
            let d = self.eval_stratum(stratum);
            derived += d;
            if prof && (d > 0 || t0.elapsed().as_millis() > 50) {
                let label = stratum
                    .iter()
                    .take(4)
                    .map(|&ci| {
                        let c = &self.clauses[ci];
                        match &c.name {
                            Some(n) => format!("{n}|{}", c.head.pred),
                            None => format!("#{}|{}", ci, c.head.pred),
                        }
                    })
                    .collect::<Vec<String>>()
                    .join(",");
                eprintln!(
                    "[prof] run stratum n={} {:.0}ms (+{d}) [{}]",
                    stratum.len(),
                    t0.elapsed().as_secs_f64() * 1000.0,
                    label
                );
            }
        }
        // invalidation passes AFTER evaluation: retractions (supersession)
        // and cross-run growth of negated predicates leave stale derived
        // rows; clear and rebuild the affected slices now that all inputs
        // are materialized. Loop to a fixpoint (aggregate value changes
        // mark their heads retracted and cascade here too).
        let neg_rules = self
            .clauses
            .iter()
            .any(|c| !c.is_fact && c.body.iter().any(|l| matches!(l, Lit::Neg(_))));
        // Each pass below re-adds the rows it rebuilt; those re-adds land in
        // the change window and, seen through `last_run_log_len`, made every
        // later iteration clear and rebuild the SAME slice again (measured
        // 2026-09-29: 7 identical rebuilds, ~4.5s each, of the 39 negation-
        // reading predicates — 86% of a full load). Only genuinely NEW
        // invalidation events may trigger the next pass: growth of a
        // negated input pred outside this loop, or retraction marks pushed
        // by the aggregate fold mid-pass (the pass's internal rounds already
        // reach every transitive dependent of what it cleared and changed).
        let mut log_mark = self.last_run_log_len;
        let mut guard = 0;
        if from_scratch {
            self.retracted.clear();
        }
        while !from_scratch {
            guard += 1;
            if guard > strata.len() + 2 {
                break;
            }
            let mut extra_clear: BTreeSet<String> = BTreeSet::new();
            if neg_rules && self.epoch > 0 {
                // second+ run: growth of a negated input pred can block rows
                // the reader derived earlier — clear and rebuild the readers.
                // A cold load (epoch 0) evaluates every reader inside the
                // strata pass after all its negated inputs were materialized,
                // and nothing retracts there (verified: retracted set empty on
                // a 63k-fact cold load), so the staleness pass is skipped.
                // A reader only goes stale when a NEW tuple of the negated
                // predicate can match its negated literal. `!current(X,
                // "bad_alias", Y)` cannot be flipped by a new
                // `current(a, "located", b)`, yet clearing on any growth of
                // `current` rebuilt all 21 negation readers of the live store
                // on every write (13-26 s, deriving +0).
                let mut grew: HashMap<&str, Vec<&[Value]>> = HashMap::new();
                for (_, (p, k)) in &self.change_log[log_mark..] {
                    grew.entry(p.as_str()).or_default().push(k.as_slice());
                }
                for c in self.clauses.iter().filter(|c| !c.is_fact) {
                    if extra_clear.contains(&c.head.pred) {
                        continue;
                    }
                    let stale = c.body.iter().any(|l| match l {
                        Lit::Neg(a) => grew.get(a.pred.as_str()).is_some_and(|keys| {
                            keys.iter().any(|k| self.pattern_may_match(&a.args, k))
                        }),
                        _ => false,
                    });
                    if stale {
                        extra_clear.insert(c.head.pred.clone());
                    }
                }
            }
            if self.retracted.is_empty() && extra_clear.is_empty() {
                break;
            }
            if prof {
                eprintln!(
                    "[prof] run negloop epoch={} retracted={} extra_clear={}",
                    self.epoch,
                    self.retracted.len(),
                    extra_clear.len()
                );
            }
            if prof {
                eprintln!(
                    "[prof] run negation_clear {:?}",
                    extra_clear.iter().collect::<Vec<_>>()
                );
            }
            let t0 = std::time::Instant::now();
            let (_, d) = self.scoped_recompute(&strata, extra_clear);
            if prof {
                eprintln!(
                    "[prof] run scoped_recompute {:.0}ms (+{d})",
                    t0.elapsed().as_secs_f64() * 1000.0
                );
            }
            derived += d;
            // consume this pass's own re-adds so the next pass triggers only
            // on events that happened AFTER the rebuild
            log_mark = self.change_log.len();
        }
        self.last_run_log_len = self.change_log.len();
        for rel in self.relations.values_mut() {
            rel.pending.clear();
        }
        self.last_run_log_len = self.change_log.len();
        self.epoch += 1;
        self.compact_logs();
        derived
    }

    /// Scoped negative delta: after retractions, clear and re-derive only the
    /// derived predicates that transitively read a retracted predicate.
    /// Unaffected derived relations are left intact; seeds are the full
    /// contents of the inputs the cleared predicates read from.
    /// Scoped negative delta, DRed-style: process dependent predicates
    /// level by level (stratum order). Clear and rebuild a dependent only
    /// if the key set of what it reads actually changed — a works_at
    /// supersession rebuilds `current` (linear) but leaves a closure that
    /// only reads the manager slice untouched. Propagation continues to
    /// deeper dependents only through predicates whose contents changed.
    fn scoped_recompute(
        &mut self,
        strata: &[Vec<usize>],
        extra_clear: BTreeSet<String>,
    ) -> (BTreeSet<usize>, usize) {
        // direct readers: pred -> IDB preds whose rules read it (pos/neg).
        // Aggregation clauses read via their temp relation and fold:
        // body -> temp -> head.
        let mut direct_readers: std::collections::BTreeMap<String, BTreeSet<String>> =
            Default::default();
        for (ci, c) in self.clauses.iter().enumerate() {
            if c.is_fact {
                continue;
            }
            if Self::is_agg_clause(c) {
                let temp = self.agg_temp_pred(ci);
                for lit in &c.body {
                    if let Lit::Pos(a) | Lit::Neg(a) = lit {
                        direct_readers
                            .entry(a.pred.clone())
                            .or_default()
                            .insert(temp.clone());
                    }
                }
                direct_readers
                    .entry(temp)
                    .or_default()
                    .insert(c.head.pred.clone());
            } else {
                for lit in &c.body {
                    if let Lit::Pos(a) | Lit::Neg(a) = lit {
                        direct_readers
                            .entry(a.pred.clone())
                            .or_default()
                            .insert(c.head.pred.clone());
                    }
                }
            }
        }
        let mut idb: BTreeSet<String> = strata
            .iter()
            .flat_map(|s| s.iter().map(|&i| self.clauses[i].head.pred.clone()))
            .collect();
        // aggregation temp relations are derived state too (they are not
        // clause heads in strata, so add them explicitly)
        for ci in 0..self.clauses.len() {
            if !self.clauses[ci].is_fact && Self::is_agg_clause(&self.clauses[ci]) {
                idb.insert(self.agg_temp_pred(ci));
            }
        }
        // pending-clear worklist starts at direct IDB dependents of
        // retracted predicates, plus any explicitly requested clears
        let mut to_clear: BTreeSet<String> = self
            .retracted
            .iter()
            .chain(extra_clear.iter())
            .flat_map(|p| direct_readers.get(p).cloned().unwrap_or_default())
            .filter(|p| idb.contains(p))
            .collect();
        for p in extra_clear {
            if idb.contains(&p) {
                to_clear.insert(p);
            }
        }
        self.retracted.clear();
        let mut evaluated: BTreeSet<usize> = BTreeSet::new();
        let mut derived = 0usize;
        // fixpoint over rounds: a change can queue readers in an
        // already-processed stratum (same-depth positive dependency), which
        // demands another pass
        let mut round = 0usize;
        let mut preexisting: std::collections::BTreeMap<String, BTreeSet<Vec<Value>>> =
            Default::default();
        while !to_clear.is_empty() && round < strata.len() + 2 {
            round += 1;
            for (si, stratum) in strata.iter().enumerate() {
                if to_clear.is_empty() {
                    break;
                }
                let mut here: BTreeSet<String> = stratum
                    .iter()
                    .map(|&i| self.clauses[i].head.pred.clone())
                    .filter(|p| to_clear.contains(p))
                    .collect();
                // aggregation temps attach to their clause's stratum
                for &i in stratum {
                    if !self.clauses[i].is_fact && Self::is_agg_clause(&self.clauses[i]) {
                        let t = self.agg_temp_pred(i);
                        if to_clear.contains(&t) {
                            here.insert(t);
                        }
                    }
                }
                if here.is_empty() {
                    continue;
                }
                to_clear = to_clear.difference(&here).cloned().collect();
                // snapshots to detect actual change
                let mut snapshots: std::collections::BTreeMap<String, BTreeSet<Vec<Value>>> =
                    Default::default();
                for p in &here {
                    if let Some(rel) = self.relations.get(p) {
                        snapshots
                            .insert(p.clone(), rel.rows.iter().map(|r| r.key.clone()).collect());
                    }
                }
                for p in &here {
                    if let Some(rel) = self.relations.get_mut(p) {
                        preexisting
                            .entry(p.clone())
                            .or_insert_with(|| rel.rows.iter().map(|r| r.key.clone()).collect());
                        if !rel.is_empty() {
                            self.feed.push(Change::Cleared(self.epoch, p.clone()));
                        }
                        rel.clear();
                    }
                }
                // seed: full contents of the body predicates of these rules
                // that were not just cleared
                let mut seeds: BTreeSet<String> = BTreeSet::new();
                for (ci, c) in self.clauses.iter().enumerate() {
                    if c.is_fact {
                        continue;
                    }
                    let owner = if Self::is_agg_clause(c) {
                        self.agg_temp_pred(ci)
                    } else {
                        c.head.pred.clone()
                    };
                    if !here.contains(&owner) {
                        continue;
                    }
                    for lit in &c.body {
                        if let Lit::Pos(a) | Lit::Neg(a) = lit {
                            if !here.contains(&a.pred) {
                                seeds.insert(a.pred.clone());
                            }
                        }
                    }
                }
                for p in seeds {
                    if let Some(rel) = self.relations.get_mut(&p) {
                        let keys: Vec<Vec<Value>> =
                            rel.rows.iter().map(|r| r.key.clone()).collect();
                        rel.pending.extend(keys);
                    }
                }
                derived += self.eval_stratum(stratum);
                evaluated.insert(si);
                // changed predicates propagate clearing to their readers
                for p in &here {
                    let now_keys: BTreeSet<Vec<Value>> = self
                        .relations
                        .get(p)
                        .map(|r| r.rows.iter().map(|x| x.key.clone()).collect())
                        .unwrap_or_default();
                    let changed = now_keys != snapshots.get(p).cloned().unwrap_or_default();
                    if changed {
                        if let Some(readers) = direct_readers.get(p) {
                            for r in readers {
                                // eval_stratum already fixpoints within a
                                // stratum (self-recursion and same-SCC readers
                                // see the final state); requeueing them only
                                // buys a redundant full-rebuild round
                                if r != p && !here.contains(r) && idb.contains(r) {
                                    to_clear.insert(r.clone());
                                }
                            }
                        }
                    }
                }
            }
        }
        // multi-round re-derivations of facts that existed before the
        // recompute are not new facts
        for (p, keys) in &preexisting {
            if let Some(rel) = self.relations.get(p) {
                let still: usize = keys.iter().filter(|k| rel.contains(k)).count();
                derived = derived.saturating_sub(still);
            }
        }
        (evaluated, derived)
    }

    /// Does this clause aggregate (has Agg terms in its head)?
    fn is_agg_clause(c: &Clause) -> bool {
        c.head.args.iter().any(|t| matches!(t, Term::Agg(..)))
    }

    /// Stable temp predicate for an aggregation clause's lowered body
    /// solutions: `__agg:{head_pred}:{clause_index}`.
    fn agg_temp_pred(&self, ci: usize) -> String {
        format!("__agg:{}:{ci}", self.clauses[ci].head.pred)
    }

    /// Lower an aggregation clause: head = temp(group args..., inner
    /// terms...); body unchanged. The ordinary evaluator enumerates all
    /// body solutions into the temp relation (set semantics = distinct
    /// (group, value) pairs, which is exactly COUNT(DISTINCT) and is
    /// idempotent for min/max/sum).
    fn lower_agg_clause(&self, ci: usize) -> Clause {
        let c = &self.clauses[ci];
        let mut args = Vec::new();
        for t in &c.head.args {
            match t {
                Term::Agg(_, inner) => args.push((**inner).clone()),
                other => args.push(other.clone()),
            }
        }
        Clause {
            name: c.name.clone(),
            head: crate::ast::Atom {
                pred: self.agg_temp_pred(ci),
                args,
            },
            body: c.body.clone(),
            is_fact: false,
        }
    }

    /// Fold one aggregation clause's temp relation into its head
    /// predicate. Groups are the temp relation's non-agg prefix; each agg
    /// position folds over its suffix column. Changed values replace the
    /// old rows (key change) so downstream recomputes propagate.
    fn fold_agg_clause(&mut self, ci: usize) -> usize {
        let c = self.clauses[ci].clone();
        let temp = self.agg_temp_pred(ci);
        let Some(rel) = self.relations.get(&temp) else {
            return 0;
        };
        // collect group data under this borrow; the fold writes below
        // need the borrow released
        let groups = {
            let group_len = c
                .head
                .args
                .iter()
                .filter(|t| !matches!(t, Term::Agg(..)))
                .count();
            let mut g: AggGroups<A> = AggGroups::default();
            for row in &rel.rows {
                let key = row.key[..group_len].to_vec();
                let e = g.entry(key).or_insert_with(|| (Vec::new(), Vec::new()));
                e.0.push(row.key[group_len..].to_vec());
                e.1.push(row.fact.ann.clone());
            }
            g
        };
        let fns: Vec<AggFn> = c
            .head
            .args
            .iter()
            .filter_map(|t| match t {
                Term::Agg(f, _) => Some(*f),
                _ => None,
            })
            .collect();
        let mut changed = 0usize;
        for (g, (rows, row_anns)) in groups {
            let mut out = g.clone();
            for (ai, f) in fns.iter().enumerate() {
                let vals: Vec<i64> = rows
                    .iter()
                    .filter_map(|r| r.get(ai).and_then(|v| v.as_int()))
                    .collect();
                let folded = match f {
                    AggFn::Count => rows.len() as i64,
                    AggFn::Min => vals.iter().min().copied().unwrap_or(0),
                    AggFn::Max => vals.iter().max().copied().unwrap_or(0),
                    AggFn::Sum => vals.iter().sum(),
                };
                out.push(Value::Int(folded));
            }
            // replace any existing row with the same group prefix
            let mut pattern: Vec<Option<Value>> = g.iter().map(|v| Some(*v)).collect();
            for _ in 0..fns.len() {
                pattern.push(None);
            }
            let old: Vec<Vec<Value>> = self
                .relations
                .get(&c.head.pred)
                .map(|r| {
                    r.lookup(&pattern)
                        .into_iter()
                        .map(|id| r.rows[id].key.clone())
                        .collect()
                })
                .unwrap_or_default();
            for o in old {
                if o != out {
                    self.retract(&c.head.pred, &o);
                    changed += 1;
                }
            }
            let exists = self
                .relations
                .get(&c.head.pred)
                .map(|r| r.contains(&out))
                .unwrap_or(false);
            if !exists {
                // witness: the first contributing temp row
                let support = Support::Rule {
                    rule: c
                        .name
                        .clone()
                        .unwrap_or_else(|| format!("agg:{}", c.head.pred)),
                    body: rows
                        .first()
                        .map(|r| {
                            let mut k = g.clone();
                            k.extend(r.iter().copied());
                            (temp.clone(), k)
                        })
                        .into_iter()
                        .collect(),
                };
                let is_new = self
                    .relations
                    .entry(c.head.pred.clone())
                    .or_default()
                    .insert(
                        out.clone(),
                        StoredFact {
                            ann: A::aggregate(&fns, row_anns.iter()),
                            supports: vec![support],
                        },
                    );
                if is_new {
                    self.feed.push(Change::Added(
                        self.epoch,
                        (c.head.pred.clone(), out.clone()),
                    ));
                    self.change_log
                        .push((self.epoch, (c.head.pred.clone(), out)));
                    changed += 1;
                }
            }
        }
        changed
    }

    /// Read-only iteration over (predicate, relation).
    pub fn relations_iter(&self) -> impl Iterator<Item = (&String, &Relation<A>)> {
        self.relations.iter()
    }

    /// All keys of one relation (read-only convenience).
    pub fn relation_keys(&self, pred: &str) -> Vec<Vec<Value>> {
        self.relations
            .get(pred)
            .map(|r| r.rows.iter().map(|x| x.key.clone()).collect())
            .unwrap_or_default()
    }

    /// Schema summary for rule authoring: each predicate with arity, row
    /// count, and up to three sample facts.
    pub fn schema_summary(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        let mut preds: Vec<&String> = self.relations.keys().collect();
        preds.sort();
        for p in preds {
            let rel = &self.relations[p];
            let arity = rel.rows.first().map(|r| r.key.len()).unwrap_or(0);
            let _ = writeln!(out, "{}/{}: {} rows", p, arity, rel.len());
            for row in rel.rows.iter().take(3) {
                let _ = writeln!(out, "  {}", self.render_fact(p, &row.key));
            }
        }
        out
    }

    /// Installed rule batches: (id, source).
    pub fn batches(&self) -> Vec<(String, String)> {
        self.rule_batches
            .iter()
            .map(|(id, src, _)| (id.clone(), src.clone()))
            .collect()
    }

    /// Rows currently held by each rule head of a batch, in first-seen
    /// order. This is what a freshly installed batch contributes; the count
    /// `run()` returns is a delta and reads 0 whenever the backfill already
    /// happened (or, after a full recompute, counts the whole store).
    pub fn batch_head_counts(&self, id: &str) -> Vec<(String, usize)> {
        let Some(pos) = self.rule_batches.iter().position(|(b, _, _)| b == id) else {
            return Vec::new();
        };
        let start = pos.checked_sub(1).map_or(0, |i| self.rule_batches[i].2);
        let end = self.rule_batches[pos].2.min(self.clauses.len());
        let mut out: Vec<(String, usize)> = Vec::new();
        for c in self.clauses[start.min(end)..end].iter().filter(|c| !c.is_fact) {
            if !out.iter().any(|(p, _)| *p == c.head.pred) {
                let n = self.relations.get(&c.head.pred).map_or(0, |r| r.len());
                out.push((c.head.pred.clone(), n));
            }
        }
        out
    }

    /// Uninstall a rule batch (revertable rules). Derived facts are
    /// recomputed on the next `run()` without the removed rules, and the
    /// rows the batch's own fact clauses already fed into base relations
    /// (e.g. `multi("r").` declarations) are removed too: otherwise a
    /// declaration stays asserted forever with no MCP way to retract it
    /// (bead lemmalog-src-l53).
    pub fn uninstall(&mut self, id: &str) -> bool {
        let Some(pos) = self.rule_batches.iter().position(|(b, _, _)| b == id) else {
            return false;
        };
        let (_, _, end) = self.rule_batches.remove(pos);
        let start = match pos.checked_sub(1).and_then(|i| self.rule_batches.get(i)) {
            Some((_, _, prev_end)) => *prev_end,
            None => 0,
        };
        if start <= end && end <= self.clauses.len() {
            let fact_clauses: Vec<_> = self.clauses[start..end]
                .iter()
                .filter(|c| c.is_fact)
                .map(|c| (c.head.pred.clone(), c.head.args.clone()))
                .collect();
            for (pred, head_args) in fact_clauses {
                let Some(args) = self.ground_args(&head_args) else {
                    continue;
                };
                let removed = self
                    .relations
                    .get_mut(&pred)
                    .map_or(false, |rel| rel.remove(&args.to_vec()));
                if removed {
                    // ponytail: a row identically asserted by an episode would
                    // be removed too; the operator can re-assert it via MCP.
                    // Proper fix = Support::Program{batch} provenance on
                    // clause-fed rows, only if this corner ever bites.
                    let entry = (pred.clone(), args.to_vec());
                    self.feed.push(Change::Retracted(self.epoch, entry.clone()));
                    self.change_log.push((self.epoch, entry));
                }
            }
            self.clauses.drain(start..end);
            // renumber the ends of later batches
            let removed = end - start;
            for (_, _, e) in self.rule_batches.iter_mut() {
                if *e > end {
                    *e -= removed;
                }
            }
        }
        self.program_dirty = true;
        true
    }

    /// Program-change recompute: clear every derived relation and reseed
    /// from all base facts, so newly installed rules backfill against the
    /// existing store and uninstalled rules' derivations disappear.
    fn program_recompute(&mut self, strata: &[Vec<usize>]) {
        let mut to_clear: BTreeSet<String> = self.ever_derived.clone();
        for s in strata {
            for &i in s {
                to_clear.insert(self.clauses[i].head.pred.clone());
            }
        }
        for p in &to_clear {
            if let Some(rel) = self.relations.get_mut(p) {
                if !rel.is_empty() {
                    self.feed.push(Change::Cleared(self.epoch, p.clone()));
                }
                rel.clear();
            }
        }
        for rel in self.relations.values_mut() {
            let keys: Vec<Vec<Value>> = rel.rows.iter().map(|r| r.key.clone()).collect();
            rel.pending.extend(keys);
        }
        self.program_dirty = false;
    }

    /// Validate the installed program (parse + stratification).
    pub fn check_program(&self) -> Result<(), Box<dyn std::error::Error>> {
        self.strata()?;
        Ok(())
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Changes whenever any row anywhere changes: per-relation versions only
    /// grow and the relation table never drops an entry (what_if restores
    /// an exact copy, versions included), so equal values mean equal rows.
    pub fn content_version(&self) -> (u64, usize) {
        let sum = self.relations.values().map(|r| r.version).sum();
        (sum, self.relations.len())
    }

    /// Seminaive evaluation of one stratum.
    ///
    /// delta_0 = every predicate's epoch-pending facts (new EDB assertions
    /// plus lower-stratum derivations of this epoch). Each iteration fires
    /// each rule once per positive relational atom, binding that atom's scan
    /// to the current delta and scanning full relations for the rest. Any
    /// new derivation contains at least one delta fact, so this is complete
    /// for set semantics; the fixpoint terminates when an iteration derives
    /// no new facts.
    fn eval_stratum(&mut self, clause_idx: &[usize]) -> usize {
        // aggregation clauses are lowered: the ordinary loop populates
        // their temp relation; the fold step afterwards materializes the
        // aggregated head facts
        let clauses: Vec<Clause> = clause_idx
            .iter()
            .map(|&i| {
                if Self::is_agg_clause(&self.clauses[i]) {
                    self.lower_agg_clause(i)
                } else {
                    self.clauses[i].clone()
                }
            })
            .collect();
        let agg_clauses: Vec<usize> = clause_idx
            .iter()
            .copied()
            .filter(|&i| Self::is_agg_clause(&self.clauses[i]))
            .collect();
        // Only the positive atoms of this stratum ever look a predicate up
        // in `delta` (fire_delta_version), so copying the pending set of
        // every other relation was pure allocation: after a full recompute
        // `pending` holds the whole store, once per stratum.
        let read_here: BTreeSet<&str> = clauses
            .iter()
            .flat_map(|c| c.body.iter())
            .filter_map(|l| match l {
                Lit::Pos(a) => Some(a.pred.as_str()),
                _ => None,
            })
            .collect();
        let mut delta: HashMap<String, BTreeSet<Vec<Value>>> = HashMap::new();
        for pred in read_here {
            if let Some(rel) = self.relations.get(pred) {
                if !rel.pending.is_empty() {
                    delta.insert(pred.to_string(), rel.pending.clone());
                }
            }
        }
        let mut total_new = 0usize;
        // ponytail: opt-in per-rule attribution (LEMMALOG_PROFILE_RUN); zero cost off
        let prof = std::env::var("LEMMALOG_PROFILE_RUN").is_ok();
        // labels exist only to attribute profile time: building them with
        // profiling off costs one `format!` per clause on every stratum pass
        let labels: Vec<String> = if prof {
            clause_idx
                .iter()
                .map(|&ci| {
                    let c = &self.clauses[ci];
                    match &c.name {
                        Some(n) => format!("{n}|{}", c.head.pred),
                        None => format!("#{ci}|{}", c.head.pred),
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut by_clause: std::collections::HashMap<String, (f64, usize)> =
            std::collections::HashMap::new();
        // Rules that read nothing this stratum writes see the same store all
        // stratum long, so their searches can run on every core ahead of the
        // sequential pass; their solutions are then stored in exactly the
        // order the sequential pass would have produced them. A head constant
        // that is not interned yet keeps the rule sequential (interning order
        // is observable through symbol ids).
        let heads_here: BTreeSet<&str> = clauses.iter().map(|c| c.head.pred.as_str()).collect();
        let parallel_safe: Vec<bool> = clauses
            .iter()
            .map(|c| {
                c.body.iter().any(|l| matches!(l, Lit::Pos(_)))
                    && c.body.iter().all(|l| match l {
                        Lit::Pos(a) | Lit::Neg(a) => !heads_here.contains(a.pred.as_str()),
                        _ => true,
                    })
                    && c.head.args.iter().all(|t| match t {
                        Term::Sym(s) => self.interner.lookup(s).is_some(),
                        _ => true,
                    })
            })
            .collect();
        let threads = self.solver_threads;
        loop {
            let mut new_facts: Vec<Key> = Vec::new();
            let mut solved = if threads > 1 {
                self.solve_safe_in_parallel(&clauses, &parallel_safe, &delta, threads)
            } else {
                HashMap::new()
            };
            for (cpos, clause) in clauses.iter().enumerate() {
                let pos: Vec<usize> = clause
                    .body
                    .iter()
                    .enumerate()
                    .filter(|(_, l)| matches!(l, Lit::Pos(_)))
                    .map(|(i, _)| i)
                    .collect();
                if pos.is_empty() {
                    // no relational atoms: fire at most once per binding of
                    // builtins (which are ground-valued, so once)
                    if let Some(env) = self.solve_builtin_only(clause) {
                        if let Some(k) = self.emit_head(clause, &env) {
                            new_facts.push(k);
                        }
                    }
                    continue;
                }
                for &ai in &pos {
                    let t0 = if prof {
                        Some(std::time::Instant::now())
                    } else {
                        None
                    };
                    let before = if prof { new_facts.len() } else { 0 };
                    match solved.remove(&(cpos, ai)) {
                        Some(chunks) => {
                            for cand in chunks.into_iter().flatten() {
                                if let Some(k) = self.emit_args(clause, cand.args, cand.ann, &cand.body) {
                                    new_facts.push(k);
                                }
                            }
                        }
                        None => self.fire_delta_version(clause, ai, &delta, &mut new_facts),
                    }
                    if let Some(t0) = t0 {
                        let e = by_clause.entry(labels[cpos].clone()).or_insert((0.0, 0));
                        e.0 += t0.elapsed().as_secs_f64() * 1000.0;
                        e.1 += new_facts.len() - before;
                    }
                }
            }
            if new_facts.is_empty() {
                break;
            }
            total_new += new_facts.len();
            delta.clear();
            for (p, a) in new_facts {
                delta.entry(p).or_default().insert(a);
            }
        }
        if prof {
            let mut rows: Vec<(&String, &(f64, usize))> = by_clause.iter().collect();
            rows.sort_by(|a, b| (b.1).0.total_cmp(&(a.1).0));
            for (label, (ms, der)) in rows.iter().take(6) {
                eprintln!("[prof] stratum rule {label} {:.0}ms (+{der})", ms);
            }
        }
        for ci in agg_clauses {
            self.fold_agg_clause(ci);
        }

        total_new
    }

    /// Solve every delta version of the parallel-safe rules on `threads`
    /// workers. Returns, per (clause position, atom), the solutions of each
    /// contiguous chunk of delta keys in key order: concatenated, they are
    /// exactly what `fire_delta_version` would emit, in the same order.
    /// Below `par_min` delta keys the threads cost more than they save and
    /// nothing is returned, which keeps every rule on the sequential path.
    fn solve_safe_in_parallel(
        &self,
        clauses: &[Clause],
        safe: &[bool],
        delta: &HashMap<String, BTreeSet<Vec<Value>>>,
        threads: usize,
    ) -> HashMap<(usize, usize), Vec<Vec<Cand<A>>>> {
        let mut jobs: Vec<(usize, usize, Vec<&Vec<Value>>)> = Vec::new();
        for (cpos, c) in clauses.iter().enumerate() {
            if !safe[cpos] {
                continue;
            }
            for (ai, l) in c.body.iter().enumerate() {
                if let Lit::Pos(a) = l {
                    if let Some(keys) = delta.get(&a.pred) {
                        jobs.push((cpos, ai, keys.iter().collect()));
                    }
                }
            }
        }
        let total: usize = jobs.iter().map(|j| j.2.len()).sum();
        if total < self.par_min.max(1) {
            return HashMap::new();
        }
        let chunk = (total / (threads * 8)).max(32);
        let tasks: Vec<(usize, usize, usize, &[&Vec<Value>])> = jobs
            .iter()
            .enumerate()
            .flat_map(|(j, (cpos, ai, keys))| {
                keys.chunks(chunk).map(move |ks| (j, *cpos, *ai, ks))
            })
            .collect();
        let next = std::sync::atomic::AtomicUsize::new(0);
        let mut results: Vec<Option<Vec<Cand<A>>>> = (0..tasks.len()).map(|_| None).collect();
        std::thread::scope(|sc| {
            let workers: Vec<_> = (0..threads)
                .map(|_| {
                    sc.spawn(|| {
                        let mut done: Vec<(usize, Vec<Cand<A>>)> = Vec::new();
                        loop {
                            let t = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(&(_, cpos, ai, ks)) = tasks.get(t) else { break };
                            done.push((t, self.solve_delta_keys(&clauses[cpos], ai, ks)));
                        }
                        done
                    })
                })
                .collect();
            for w in workers {
                for (t, cands) in w.join().expect("solver thread panicked") {
                    results[t] = Some(cands);
                }
            }
        });
        let mut out: HashMap<(usize, usize), Vec<Vec<Cand<A>>>> = HashMap::new();
        for ((_, cpos, ai, _), r) in tasks.iter().zip(results) {
            out.entry((*cpos, *ai)).or_default().push(r.expect("every task ran"));
        }
        out
    }

    /// `fire_delta_version` for a slice of delta keys, read-only: the same
    /// search, with solutions recorded instead of stored.
    fn solve_delta_keys(&self, clause: &Clause, ai: usize, keys: &[&Vec<Value>]) -> Vec<Cand<A>> {
        let Lit::Pos(atom) = &clause.body[ai] else {
            return Vec::new();
        };
        let mut col = Collect { e: self, out: Vec::new() };
        for &k in keys {
            let ann = match self.relations.get(&atom.pred).and_then(|r| r.get(k)) {
                Some(f) => f.ann.clone(),
                None => continue,
            };
            let mut env = Env::new();
            env.ann = A::one().times(&ann);
            env.body_keys = vec![(atom.pred.clone(), k.clone())];
            if !self.bind_args(&atom.args, k, &mut env) {
                continue;
            }
            solve(&mut col, clause, 0, ai, &mut env);
        }
        col.out
    }

    /// Fire one delta version of a rule: body atom `ai` binds against delta
    /// tuples; all other relational atoms scan full relations.
    fn fire_delta_version(
        &mut self,
        clause: &Clause,
        ai: usize,
        delta: &HashMap<String, BTreeSet<Vec<Value>>>,
        out: &mut Vec<Key>,
    ) {
        let atom = match &clause.body[ai] {
            Lit::Pos(a) => a,
            _ => return,
        };
        // `delta` is the caller's local map, not part of `self`, so it can be
        // walked by reference while the rule body mutates the store.
        let delta_keys = match delta.get(&atom.pred) {
            Some(s) => s,
            None => return,
        };
        for k in delta_keys {
            let ann = match self.relations.get(&atom.pred).and_then(|r| r.get(k)) {
                Some(f) => f.ann.clone(),
                None => continue,
            };
            let mut env = Env::new();
            env.ann = A::one().times(&ann);
            env.body_keys = vec![(atom.pred.clone(), k.clone())];
            if !self.bind_args(&atom.args, &k, &mut env) {
                continue;
            }
            self.solve_rest(clause, 0, Some(ai), &mut env, out);
        }
    }

    fn solve_builtin_only(&mut self, clause: &Clause) -> Option<Env<A>> {
        let mut env = Env::new();
        let mut out = Vec::new();
        // reuse solve_rest with skip = None; it emits heads too, so instead
        // evaluate lits manually via a trick: solve_rest with a sentinel that
        // never matches a body index.
        let impossible_skip = usize::MAX;
        if self.solve_all(clause, 0, impossible_skip, &mut env, &mut out) {
            let _ = out;
            Some(env)
        } else {
            None
        }
    }

    /// Resolve body lits from index `i` onward. `skip` bypasses an atom
    /// (already bound by the delta version). Emits heads; returns whether at
    /// least one solution was found.
    fn solve_rest(
        &mut self,
        clause: &Clause,
        i: usize,
        skip: Option<usize>,
        env: &mut Env<A>,
        out: &mut Vec<Key>,
    ) -> bool {
        self.solve_all(clause, i, skip.unwrap_or(usize::MAX), env, out)
    }

    fn solve_all(
        &mut self,
        clause: &Clause,
        i: usize,
        skip: usize,
        env: &mut Env<A>,
        out: &mut Vec<Key>,
    ) -> bool {
        solve(&mut Emit { e: self, out }, clause, i, skip, env)
    }

    /// The single reading of a symbol constant: the symbol the store knows
    /// under that name, else the integer the name spells, else nothing.
    ///
    /// The store coerces digit-looking objects to `Int` and `display` prints
    /// them bare, so `"3"` is how such a value is copied out of a result.
    /// Used to be lookup-only per call site, so the index probe and the row
    /// filter disagreed: a constant that named no symbol resolved to
    /// "matches nothing" and the goal answered a false "no such fact" for a
    /// fact that exists (measured 2026-09-15 on the live store:
    /// `current("lemmalog_feeder", "coste", "3")` missed a row that the bare
    /// `3` found; 413 `current` rows hold an Int object).
    pub fn const_of(&self, name: &str) -> Option<Value> {
        match self.interner.lookup(name) {
            Some(sym) => Some(Value::Sym(sym)),
            None => name.parse::<i64>().ok().map(Value::Int),
        }
    }

    /// Resolve a pattern's terms against env into concrete bound values
    /// (None = unbound). Unknown symbols resolve to a sentinel that matches
    /// nothing, so lookups short-circuit.
    fn resolve_bound(&self, pat: &[Term], env: &Env<A>) -> Vec<Option<Value>> {
        pat.iter()
            .map(|t| match t {
                Term::Int(i) => Some(Value::Int(*i)),
                Term::Agg(..) => None, // never matches: aggregates are heads-only
                Term::Var(v) => env.map.get(v).copied(),
                // unknown names are the "matches nothing" sentinel
                Term::Sym(s) => Some(self.const_of(s).unwrap_or(Value::Int(i64::MIN))),
                Term::Wildcard => None,
            })
            .collect()
    }

    /// The annotation of the first fact matching `atom` under `env`, or
    /// `None` for an absence. Was `matches_any -> bool`; a negated literal
    /// now needs the matching annotation, not just its existence.
    fn match_ann(&self, atom: &crate::ast::Atom, env: &Env<A>) -> Option<A> {
        let bound = self.resolve_bound(&atom.args, env);
        let ids = match self.relations.get(&atom.pred) {
            Some(rel) => rel.lookup(&bound),
            None => return None,
        };
        for id in ids {
            let k = self.relations[&atom.pred].rows[id].key.clone();
            let mut e = env.clone();
            if self.bind_args(&atom.args, &k, &mut e) {
                return Some(self.relations[&atom.pred].rows[id].fact.ann.clone());
            }
        }
        None
    }

    /// Could `key` match the literal pattern `pat` under SOME binding?
    /// Only constants can rule a tuple out; variables (even repeated ones),
    /// wildcards and aggregates answer "maybe", so a `false` is a proof that
    /// no binding of the literal sees this tuple.
    fn pattern_may_match(&self, pat: &[Term], key: &[Value]) -> bool {
        pat.len() == key.len()
            && pat.iter().zip(key).all(|(p, v)| match p {
                Term::Int(i) => Value::Int(*i) == *v,
                Term::Sym(s) => self.const_of(s) == Some(*v),
                Term::Var(_) | Term::Wildcard | Term::Agg(..) => true,
            })
    }

    fn resolve_term(&self, t: &Term, env: &Env<A>) -> Option<Value> {
        match t {
            Term::Var(_) => env.lookup(t),
            Term::Int(i) => Some(Value::Int(*i)),
            Term::Sym(s) => self.const_of(s),
            Term::Wildcard => None,
            Term::Agg(..) => None, // heads-only; never resolved in bodies
        }
    }

    fn bind_args(&self, pat: &[Term], args: &[Value], env: &mut Env<A>) -> bool {
        if pat.len() != args.len() {
            return false;
        }
        for (p, a) in pat.iter().zip(args) {
            let ok = match p {
                Term::Wildcard => true,
                Term::Agg(..) => false,
                Term::Var(v) => match env.map.get(v) {
                    Some(bound) => *bound == *a,
                    None => {
                        env.bind(v, *a);
                        true
                    }
                },
                Term::Int(i) => Value::Int(*i) == *a,
                Term::Sym(s) => self.const_of(s) == Some(*a),
            };
            if !ok {
                return false;
            }
        }
        true
    }

    fn ground_args(&mut self, pat: &[Term]) -> Option<Vec<Value>> {
        pat.iter()
            .map(|p| match p {
                Term::Sym(s) => Some(Value::Sym(self.interner.intern(s))),
                Term::Int(i) => Some(Value::Int(*i)),
                _ => None,
            })
            .collect()
    }

    fn emit_head(&mut self, clause: &Clause, env: &Env<A>) -> Option<Key> {
        let mut args = Vec::with_capacity(clause.head.args.len());
        for t in &clause.head.args {
            let v = match t {
                Term::Sym(s) => Value::Sym(self.interner.intern(s)),
                Term::Int(i) => Value::Int(*i),
                Term::Var(v) => *env.map.get(v)?,
                Term::Wildcard => return None, // safety: no unbound heads
                Term::Agg(..) => return None,  // agg rules are lowered, never emitted
            };
            args.push(v);
        }
        self.emit_args(clause, args, env.ann.clone(), &env.body_keys)
    }

    /// `emit_head`'s head arguments without interning: `None` when a head
    /// constant is not yet a symbol (the caller then keeps that rule on the
    /// sequential path, where interning order stays what it always was).
    fn head_args_ro(&self, clause: &Clause, env: &Env<A>) -> Option<Vec<Value>> {
        let mut args = Vec::with_capacity(clause.head.args.len());
        for t in &clause.head.args {
            args.push(match t {
                Term::Sym(s) => Value::Sym(self.interner.lookup(s)?),
                Term::Int(i) => Value::Int(*i),
                Term::Var(v) => *env.map.get(v)?,
                Term::Wildcard | Term::Agg(..) => return None,
            });
        }
        Some(args)
    }

    /// Store one derivation of `clause` with head `args`: merge into an
    /// existing row or insert a new one. Shared by the immediate path and by
    /// candidates collected on worker threads, so both store identically.
    fn emit_args(&mut self, clause: &Clause, args: Vec<Value>, ann: A, body: &[Key]) -> Option<Key> {
        // Stamp the body product with this derivation's identity before it is
        // summed into the head; the default impl is a no-op. The identity is
        // the clause's content, not `rule` - `rule` is the why() label, which
        // is shared by every unnamed clause of one head predicate.
        let mut ann = ann;
        if A::derives() {
            ann = ann.derive(clause.id(), body);
        }
        // Duplicate emission is the hot path in recursive fixpoints (each
        // derivation arrives once per body-atom permutation): `rule` and the
        // whole witness path are only needed to record a support under the
        // cap, so build them lazily.
        if let Some(rel) = self.relations.get_mut(&clause.head.pred) {
            if let Some(existing) = rel.get(&args) {
                let support = if existing.supports.len() >= SUPPORT_CAP {
                    // discarded under the cap; a one-unit value is cheapest
                    Support::Base
                } else {
                    Support::Rule {
                        rule: clause
                            .name
                            .clone()
                            .unwrap_or_else(|| format!("rule/{}", clause.head.pred)),
                        body: body.to_vec(),
                    }
                };
                if rel.merge_ann(&args, &ann, support) {
                    return None;
                }
            }
        }
        let rel = self.relations.entry(clause.head.pred.clone()).or_default();
        let key = (clause.head.pred.clone(), args.clone());
        let is_new = rel.insert(
            key.1.clone(),
            StoredFact {
                ann,
                supports: vec![Support::Rule {
                    rule: clause
                        .name
                        .clone()
                        .unwrap_or_else(|| format!("rule/{}", clause.head.pred)),
                    body: body.to_vec(),
                }],
            },
        );
        if is_new {
            let out = key.clone();
            self.feed.push(Change::Added(self.epoch, key));
            self.change_log.push((self.epoch, out.clone()));
            Some(out)
        } else {
            None
        }
    }

    // -------------------------------------------------------------- queries

    /// Query a predicate with a pattern; `None` slots are wildcards.
    /// Index-aware: bound positions select the smallest bucket instead of
    /// scanning the relation.
    pub fn query(&self, pred: &str, pattern: &[Option<Value>]) -> Vec<(Vec<Value>, A)> {
        let mut out = Vec::new();
        let Some(rel) = self.relations.get(pred) else {
            return out;
        };
        let ids: Vec<usize> = if pattern.iter().any(|p| p.is_some()) {
            rel.lookup(pattern)
        } else {
            (0..rel.rows.len()).collect()
        };
        for id in ids {
            let row = &rel.rows[id];
            if !pattern.is_empty() && pattern.len() != row.key.len() {
                return Vec::new();
            }
            if pattern
                .iter()
                .zip(&row.key)
                .all(|(p, v)| p.as_ref().map(|pv| pv == v).unwrap_or(true))
            {
                out.push((row.key.clone(), row.fact.ann.clone()));
            }
        }
        out
    }

    pub fn fact(&self, pred: &str, args: &[Value]) -> Option<StoredFact<A>> {
        self.relations.get(pred).and_then(|r| r.get(args)).cloned()
    }

    /// Demand-driven query (magic sets): answers a goal like
    /// `reports_to("n0", Y)` WITHOUT materializing the full fixpoint of
    /// `reports_to`. The rewritten demand program is installed, evaluated,
    /// and removed; the base store is untouched. `last_demand_facts`
    /// records how many facts the demand evaluation derived (the
    /// demand-relevant slice) for observability.
    pub fn ask_deep(&mut self, goal: &str) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let prog = crate::ast::parse_program(&format!("{goal}."))?;
        if prog.len() != 1 || !prog[0].is_fact {
            return Err(crate::ast::ParseError(format!(
                "ask_deep: expected a single atom, got {goal:?}"
            ))
            .into());
        }
        let head = &prog[0].head;
        // goal over an EDB predicate: no rewriting needed
        if !self.clauses.iter().any(|c| c.head.pred == head.pred) {
            return Ok(self.ask(goal)?);
        }
        // goal over a materialized derived predicate: read the store
        // directly (the demand machinery is for unmaterialized predicates;
        // callers keep materialization fresh via run/maintain)
        if self
            .relations
            .get(&head.pred)
            .map(|r| !r.is_empty())
            .unwrap_or(false)
        {
            return Ok(self.ask(goal)?);
        }
        let materialized: std::collections::BTreeSet<String> = self
            .relations
            .iter()
            .filter(|(_, rel)| !rel.is_empty())
            .map(|(p, _)| p.clone())
            .collect();
        let demand = crate::magic::build(&self.clauses, head, &materialized)?;
        let relations_before: std::collections::BTreeSet<String> =
            self.relations.keys().cloned().collect();
        let saved_clauses = std::mem::replace(&mut self.clauses, demand.clauses);
        self.check_program()?;
        self.run();
        // stats: facts created by the demand program
        let mut created = 0usize;
        for name in self.relations.keys() {
            if !relations_before.contains(name) {
                created += self.relations[name].len();
            }
        }
        self.last_demand_facts = created;
        // answer from the adorned predicate
        let answer_pred = demand.answer_pred;
        let rows = {
            let vars: Vec<&String> = head
                .args
                .iter()
                .filter_map(|t| match t {
                    Term::Var(v) => Some(v),
                    _ => None,
                })
                .collect();
            let mut rows = Vec::new();
            if let Some(rel) = self.relations.get(&answer_pred) {
                for row in &rel.rows {
                    let mut env = Env::new();
                    if self.bind_args(&head.args, &row.key, &mut env) {
                        let row_str: Vec<String> = vars
                            .iter()
                            .map(|v| {
                                let val = env
                                    .map
                                    .get(*v)
                                    .map(|x| self.interner.display(x))
                                    .unwrap_or_else(|| "_".into());
                                format!("{}={}", v, val)
                            })
                            .collect();
                        rows.push(row_str.join(", "));
                    }
                }
            }
            if vars.is_empty() && !rows.is_empty() {
                rows = vec![String::new()];
            }
            rows
        };
        // cleanup: restore the base program, drop demand-only relations
        self.clauses = saved_clauses;
        self.relations
            .retain(|name, _| relations_before.contains(name));
        Ok(rows)
    }

    /// Ask a conjunctive-free ground-or-varied atom, e.g.
    /// `current("alice", R, O)` or `reports_to(X, "carol")`, and get the
    /// variable bindings. Read-only, side-effect-free, terminating: the
    /// agent-facing query surface. Returns rendered rows like
    /// `R=works_at, O=acme`; a ground goal yields one empty-string row if
    /// the fact holds.
    pub fn ask(&self, goal: &str) -> Result<Vec<String>, crate::ast::ParseError> {
        let prog = crate::ast::parse_program(&format!("{goal}."))?;
        if prog.len() != 1 || !prog[0].is_fact {
            return Err(crate::ast::ParseError(format!(
                "ask: expected a single atom, got {goal:?}"
            )));
        }
        let head = &prog[0].head;
        let vars: Vec<&String> = head
            .args
            .iter()
            .filter_map(|t| match t {
                Term::Var(v) => Some(v),
                _ => None,
            })
            .collect();
        let mut rows = Vec::new();
        if let Some(rel) = self.relations.get(&head.pred) {
            let bound = self.resolve_bound(&head.args, &Env::new());
            let ids = if bound.iter().any(|b| b.is_some()) {
                rel.lookup(&bound)
            } else {
                (0..rel.rows.len()).collect()
            };
            for id in ids {
                let k = &rel.rows[id].key;
                let mut env = Env::new();
                if self.bind_args(&head.args, k, &mut env) {
                    let row: Vec<String> = vars
                        .iter()
                        .map(|v| {
                            let val = env
                                .map
                                .get(*v)
                                .map(|x| self.interner.display(x))
                                .unwrap_or_else(|| "_".into());
                            format!("{}={}", v, val)
                        })
                        .collect();
                    rows.push(row.join(", "));
                }
            }
        }
        if vars.is_empty() && !rows.is_empty() {
            rows = vec![String::new()];
        }
        Ok(rows)
    }

    // -------------------------------------------------------------- why

    /// Render a proof tree for a fact (cycle-safe).
    pub fn why(&self, pred: &str, args: &[Value]) -> String {
        let mut out = String::new();
        self.why_rec(pred, args, 0, &mut out, &mut BTreeSet::new());
        out
    }

    fn why_rec(
        &self,
        pred: &str,
        args: &[Value],
        indent: usize,
        out: &mut String,
        seen: &mut BTreeSet<Key>,
    ) {
        let pad = "  ".repeat(indent);
        let rendered = self.render_fact(pred, args);
        let f = match self.relations.get(pred).and_then(|r| r.get(args)) {
            Some(f) => f.clone(),
            None => {
                let _ = writeln!(out, "{pad}{rendered}  [unknown fact]");
                return;
            }
        };
        if !seen.insert((pred.to_string(), args.to_vec())) {
            let _ = writeln!(out, "{pad}{rendered}  [cycle: shown above]");
            return;
        }
        let _ = writeln!(out, "{pad}{rendered}  {}", f.ann.render());
        // render one witness derivation per distinct rule (further
        // witnesses of the same rule add no explanatory power)
        let mut shown_rules: BTreeSet<&str> = BTreeSet::new();
        let mut shown_any = false;
        for s in &f.supports {
            match s {
                Support::Base => {
                    if shown_rules.insert("«base»") {
                        let _ = writeln!(out, "{pad}  \u{21b3} asserted (base fact)");
                        shown_any = true;
                    }
                }
                Support::Rule { rule, body } => {
                    if shown_rules.insert(rule.as_str()) {
                        let _ = writeln!(out, "{pad}  \u{21b3} via {rule}");
                        for (p, a) in body {
                            self.why_rec(p, a, indent + 2, out, seen);
                        }
                        shown_any = true;
                    }
                }
            }
        }
        if !shown_any && !f.supports.is_empty() {
            let _ = writeln!(out, "{pad}  \u{21b3} (witnesses already shown above)");
        }
    }

    pub fn render_fact(&self, pred: &str, args: &[Value]) -> String {
        let rendered: Vec<String> = args.iter().map(|v| self.interner.display(v)).collect();
        format!("{}({})", pred, rendered.join(", "))
    }
}

/// Linearize an additive integer expression around its unique unbound
/// variable: returns (coeff, const, Some(var)) where expr = coeff*var+const,
/// or (0, value, None) when fully bound. None when not linear / two unbound
/// variables / symbol-typed.
fn linearize<A>(e: &crate::ast::Expr, env: &Env<A>) -> Option<(i64, i64, Option<String>)> {
    use crate::ast::Expr;
    match e {
        Expr::T(Term::Int(i)) => Some((0, *i, None)),
        Expr::T(Term::Var(v)) => match env.map.get(v) {
            Some(Value::Int(x)) => Some((0, *x, None)),
            None => Some((1, 0, Some(v.clone()))),
            Some(Value::Sym(_)) => None,
        },
        Expr::T(_) => None,
        Expr::Add(a, b) => {
            let (c1, k1, v1) = linearize(a, env)?;
            let (c2, k2, v2) = linearize(b, env)?;
            combine(v1, v2, c1 + c2, k1 + k2)
        }
        Expr::Sub(a, b) => {
            let (c1, k1, v1) = linearize(a, env)?;
            let (c2, k2, v2) = linearize(b, env)?;
            combine(v1, v2, c1 - c2, k1 - k2)
        }
    }
}

fn combine(
    v1: Option<String>,
    v2: Option<String>,
    c: i64,
    k: i64,
) -> Option<(i64, i64, Option<String>)> {
    let v = match (v1, v2) {
        (None, None) => None,
        (Some(v), None) | (None, Some(v)) => Some(v),
        (Some(_), Some(_)) => return None, // two unbound vars: not linear
    };
    Some((c, k, v))
}

/// DFS reachability over the IDB dependency graph.
/// The one join search. `L` decides what a solution does: `Emit` stores it
/// at once (the sequential evaluator, whose later lookups may see it), and
/// `Collect` only records it, read-only, so independent rules can be solved
/// on several threads and emitted afterwards in the sequential order.
fn solve<A: Annotation, L: Leaf<A>>(
    s: &mut L,
    clause: &Clause,
    i: usize,
    skip: usize,
    env: &mut Env<A>,
) -> bool {
    if i == clause.body.len() {
        return s.leaf(clause, env);
    }
    if i == skip {
        return solve(s, clause, i + 1, skip, env);
    }
    match &clause.body[i] {
        Lit::Pos(atom) => {
            let bound = s.eng().resolve_bound(&atom.args, env);
            let ids = match s.eng().relations.get(&atom.pred) {
                Some(rel) => rel.lookup(&bound),
                None => Vec::new(),
            };
            let mut any = false;
            let outer = env.mark();
            for id in ids {
                // fetch under a fresh immutable borrow; ids stay valid
                // because rows are never removed mid-stratum (retraction
                // only happens between runs)
                let (k, ann) = {
                    let rel = match s.eng().relations.get(&atom.pred) {
                        Some(r) => r,
                        None => continue,
                    };
                    let row = &rel.rows[id];
                    (row.key.clone(), row.fact.ann.clone())
                };
                let mark = env.mark();
                env.ann = env.ann.times(&ann);
                env.body_keys.push((atom.pred.clone(), k.clone()));
                if s.eng().bind_args(&atom.args, &k, env)
                    && solve(s, clause, i + 1, skip, env)
                {
                    any = true;
                }
                env.undo(&mark);
            }
            env.undo(&outer);
            any
        }
        Lit::Neg(atom) => {
            // negation-as-absence against the full relation; the stratum
            // is already complete for lower-stratum predicates
            // Negation is the one site where an annotation can change which
            // facts EXIST, so it goes through the trait rather than through a
            // bare existence test. The default `negate` reproduces
            // negation-as-absence exactly: a match yields `zero()`, which
            // prunes here just as `return false` did, and an absence yields
            // `one()`, which multiplies away.
            let factor = A::negate(s.eng().match_ann(atom, env).as_ref());
            if factor.is_zero() {
                return false;
            }
            let mark = env.mark();
            env.ann = env.ann.times(&factor);
            let any = solve(s, clause, i + 1, skip, env);
            env.undo(&mark);
            any
        }
        Lit::Now(t) => match t {
            Term::Wildcard => solve(s, clause, i + 1, skip, env),
            Term::Int(v) => {
                if *v == s.eng().now {
                    solve(s, clause, i + 1, skip, env)
                } else {
                    false
                }
            }
            Term::Agg(..) => false, // aggregates never appear in bodies
            Term::Var(v) => match env.map.get(v) {
                Some(Value::Int(x)) if *x == s.eng().now => {
                    solve(s, clause, i + 1, skip, env)
                }
                Some(_) => false,
                None => {
                    env.bind(v, Value::Int(s.eng().now));
                    solve(s, clause, i + 1, skip, env)
                }
            },
            Term::Sym(_) => false,
        },
        Lit::Cmp(op, a, b) => {
            use crate::ast::Expr;
            let av = s.eng().resolve_term(a, env);
            // plain-term RHS (covers symbol equality) first
            if let Expr::T(bt) = b {
                match (av, s.eng().resolve_term(bt, env)) {
                    (Some(av), Some(bv)) => {
                        return if cmp_holds(*op, av, bv) {
                            solve(s, clause, i + 1, skip, env)
                        } else {
                            false
                        };
                    }
                    (None, Some(bv)) => {
                        if let Term::Var(v) = a {
                            env.bind(v, bv);
                            return solve(s, clause, i + 1, skip, env);
                        }
                        return false;
                    }
                    _ => {}
                }
            }
            // arithmetic path: expr = coeff * X + const
            if let Some((coeff, c, var)) = linearize(b, env) {
                match (av, coeff) {
                    (Some(av), 0) => {
                        return if cmp_holds(*op, av, Value::Int(c)) {
                            solve(s, clause, i + 1, skip, env)
                        } else {
                            false
                        };
                    }
                    (Some(av), 1) => {
                        // RHS is X + c; solvable for equality: av = X + c
                        if *op == CmpOp::Eq {
                            if let (Some(v), Some(ai)) = (var.as_ref(), av.as_int()) {
                                env.bind(v, Value::Int(ai - c));
                                return solve(s, clause, i + 1, skip, env);
                            }
                        }
                    }
                    (None, 0) => {
                        if let Term::Var(v) = a {
                            env.bind(v, Value::Int(c));
                            return solve(s, clause, i + 1, skip, env);
                        }
                    }
                    _ => {}
                }
            }
            false
        }
    }
}

trait Leaf<A: Annotation> {
    fn eng(&self) -> &Engine<A>;
    fn leaf(&mut self, clause: &Clause, env: &Env<A>) -> bool;
}

struct Emit<'a, A: Annotation> {
    e: &'a mut Engine<A>,
    out: &'a mut Vec<Key>,
}

impl<A: Annotation> Leaf<A> for Emit<'_, A> {
    fn eng(&self) -> &Engine<A> {
        self.e
    }
    fn leaf(&mut self, clause: &Clause, env: &Env<A>) -> bool {
        match self.e.emit_head(clause, env) {
            Some(k) => {
                self.out.push(k);
                true
            }
            None => false,
        }
    }
}

/// A solution found by a read-only search, emitted later.
struct Cand<A> {
    args: Vec<Value>,
    ann: A,
    body: Vec<Key>,
}

struct Collect<'a, A: Annotation> {
    e: &'a Engine<A>,
    out: Vec<Cand<A>>,
}

impl<A: Annotation> Leaf<A> for Collect<'_, A> {
    fn eng(&self) -> &Engine<A> {
        self.e
    }
    fn leaf(&mut self, clause: &Clause, env: &Env<A>) -> bool {
        match self.e.head_args_ro(clause, env) {
            Some(args) => {
                self.out.push(Cand {
                    args,
                    ann: env.ann.clone(),
                    body: env.body_keys.clone(),
                });
                true
            }
            None => false,
        }
    }
}


/// Worker threads for rule solving: `LEMMALOG_THREADS`, else every core.
fn worker_threads() -> usize {
    std::env::var("LEMMALOG_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
        .max(1)
}

fn reaches(deps: &HashMap<&str, Vec<(&str, bool)>>, from: &str, to: &str) -> bool {
    let mut seen = BTreeSet::new();
    let mut stack = vec![from];
    while let Some(n) = stack.pop() {
        if n == to {
            return true;
        }
        if !seen.insert(n) {
            continue;
        }
        if let Some(edges) = deps.get(n) {
            for (next, _) in edges {
                stack.push(next);
            }
        }
    }
    false
}

/// Text form of an [`Engine::ask`] answer for surfaces that show a caller a
/// string (MCP `lemmalog_query`, the CLI): `None` = no rows, `Some(text)` =
/// the answer. A *ground* goal that HOLDS binds no variable, and `ask`
/// reports it as one empty row, so the obvious `rows.join("\n")` yields "":
/// an empty answer that every reader takes as "that fact does not exist"
/// (measured 2026-09-15 on the live store: `multi("provee")` — 94 rows when
/// asked free — answered nothing, while a genuine miss answers prose).
/// Keep the distinction here, where the rows are still rows.
pub fn answer_text(rows: &[String]) -> Option<String> {
    if rows.is_empty() {
        return None;
    }
    let text = rows.join("\n");
    if text.is_empty() {
        // every row is empty => the goal was ground and it holds
        return Some("true — the ground goal holds (no variables to bind)".to_string());
    }
    Some(text)
}

fn cmp_holds(op: CmpOp, a: Value, b: Value) -> bool {
    match op {
        CmpOp::Lt => a < b,
        CmpOp::Le => a <= b,
        CmpOp::Gt => a > b,
        CmpOp::Ge => a >= b,
        CmpOp::Eq => a == b,
        CmpOp::Ne => a != b,
    }
}

/// Position of `valid_from` in an `edge` row; `valid_to` is the next column.
const EDGE_VALID_FROM: usize = 3;

/// Whether `c` uses the clock only in ways whose flips are exactly the
/// `edge` valid-from/valid-to timestamps, so that scanning those two columns
/// decides whether a clock advance can change this clause's answer.
///
/// Clauses that never bind `now` are trivially fine. For one that does, the
/// clock variable may appear only as one side of a bare comparison whose
/// other side is a variable bound, in this same clause, to a positive `edge`
/// atom's valid-from or valid-to. Everything else is rejected: arithmetic on
/// the clock, comparison against a constant or against a timestamp from
/// another predicate, using the clock as a join value, or projecting it into
/// the head.
fn clock_use_is_edge_bounded(c: &Clause) -> bool {
    let mut boundaries: BTreeSet<&str> = BTreeSet::new();
    for lit in &c.body {
        if let Lit::Pos(atom) = lit {
            if atom.pred == "edge" {
                for arg in atom.args.iter().skip(EDGE_VALID_FROM).take(2) {
                    if let Term::Var(v) = arg {
                        boundaries.insert(v.as_str());
                    }
                }
            }
        }
    }

    for lit in &c.body {
        let Lit::Now(term) = lit else { continue };
        // `now(0)` pins the view to a literal instant: nothing to scan for.
        let Term::Var(clock) = term else { return false };

        if c.head.args.iter().any(|a| term_mentions(a, clock)) {
            return false;
        }
        for other in &c.body {
            match other {
                Lit::Now(_) => {}
                Lit::Pos(atom) | Lit::Neg(atom) => {
                    if atom.args.iter().any(|a| term_mentions(a, clock)) {
                        return false;
                    }
                }
                Lit::Cmp(_, lhs, rhs) => {
                    if !term_mentions(lhs, clock) && !expr_mentions(rhs, clock) {
                        continue;
                    }
                    let bounded = match (lhs, rhs) {
                        (Term::Var(l), Expr::T(Term::Var(r))) => {
                            (l == clock && boundaries.contains(r.as_str()))
                                || (r == clock && boundaries.contains(l.as_str()))
                        }
                        _ => false,
                    };
                    if !bounded {
                        return false;
                    }
                }
            }
        }
    }
    true
}

fn term_mentions(t: &Term, var: &str) -> bool {
    match t {
        Term::Var(v) => v == var,
        Term::Agg(_, inner) => term_mentions(inner, var),
        _ => false,
    }
}

fn expr_mentions(e: &Expr, var: &str) -> bool {
    match e {
        Expr::T(t) => term_mentions(t, var),
        Expr::Add(a, b) | Expr::Sub(a, b) => expr_mentions(a, var) || expr_mentions(b, var),
    }
}

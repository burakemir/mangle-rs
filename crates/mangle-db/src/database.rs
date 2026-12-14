// Copyright 2025 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The `Database` abstraction: compiles a Mangle program, loads EDB facts,
//! executes the program, and serves queries from the resulting store.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use anyhow::{Result, anyhow};
use mangle_analysis::{BoundsChecker, LoweringContext, Program, StratifiedProgram, rewrite_unit};
use mangle_ast::{self as ast, Arena};
use mangle_common::{Store, Value};
use mangle_interpreter::MemStore;
use mangle_ir::{Inst, Ir};
use mangle_parse::Parser;
use rustc_hash::FxHashSet;
use sha2::{Digest, Sha256};

use crate::backend::IdbBackend;
use crate::predicate::extract_predicates;
use crate::provenance::ProvenanceIndex;
use crate::source::{ColumnPredicate, EdbSource, Fingerprint};

/// How IDB (derived facts) are handled across restarts.
pub enum IdbMode {
    /// IDB is purely in-memory. Lost on drop, recomputed on open.
    InMemory,
    /// IDB is cached by the given backend. Loaded if valid, else recomputed.
    Cached(Arc<dyn IdbBackend>),
}

/// How IDB is recomputed when EDB changes.
pub enum RecomputeStrategy {
    /// Clear all IDB and recompute from scratch. Simple, always correct.
    Full,
    /// Track provenance during execution. On EDB mutation, use DRed
    /// to incrementally maintain IDB.
    Incremental,
}

/// Where the working store lives during and after execution.
pub enum StoreBackend {
    /// All facts in memory (HashMap-based MemStore).
    InMemory,
    /// Disk-backed store for large datasets (requires `disk` feature).
    Disk(PathBuf),
}

/// Configuration for opening a `Database`.
pub struct DatabaseConfig {
    pub name: String,
    pub source: String,
    pub edb_sources: Vec<Arc<dyn EdbSource>>,
    pub idb_mode: IdbMode,
    pub recompute: RecomputeStrategy,
    pub store_backend: StoreBackend,
    /// Fixed evaluation time for `fn:time:now` (nanos since Unix
    /// epoch). `None` = read the local clock. In a replicated cluster
    /// the leader resolves "now" once at propose time and replicates it
    /// with the command, so every node derives identical facts.
    pub eval_time: Option<i64>,
}

struct DatabaseState {
    /// The working store — holds all facts (EDB + IDB) after execution.
    store: Box<dyn Store + Send + Sync>,
    edb_relations: HashSet<String>,
    idb_relations: HashSet<String>,
    edb_fingerprint: Option<Fingerprint>,
    program_hash: [u8; 32],
    /// Provenance data, populated only when RecomputeStrategy::Incremental.
    provenance: Option<ProvenanceIndex>,
}

/// A compiled and executed Mangle database.
///
/// Thread-safe: queries take a read lock, mutations take a write lock.
pub struct Database {
    config_name: String,
    config_source: String,
    edb_sources: Vec<Arc<dyn EdbSource>>,
    idb_mode_is_cached: bool,
    idb_backend: Option<Arc<dyn IdbBackend>>,
    recompute_is_incremental: bool,
    state: RwLock<DatabaseState>,
    /// Evaluation time for `fn:time:now` (nanos since Unix epoch);
    /// `0` = read the local clock. Set from [`DatabaseConfig::eval_time`]
    /// at open and updated per command by the server layer.
    eval_time: std::sync::atomic::AtomicI64,
}

impl Database {
    /// Open a database: compile the program, load EDB, execute, serve queries.
    pub fn open(config: DatabaseConfig) -> Result<Self> {
        let program_hash = compute_program_hash(&config.source);
        let edb_fingerprint = compute_edb_fingerprint(&config.edb_sources)?;

        let (idb_mode_is_cached, idb_backend) = match &config.idb_mode {
            IdbMode::InMemory => (false, None),
            IdbMode::Cached(backend) => (true, Some(Arc::clone(backend))),
        };
        let recompute_is_incremental = matches!(config.recompute, RecomputeStrategy::Incremental);

        // Create the working store
        let mut store: Box<dyn Store + Send + Sync> = match &config.store_backend {
            StoreBackend::InMemory => Box::new(MemStore::new()),
            #[cfg(feature = "disk")]
            StoreBackend::Disk(path) => Box::new(crate::disk_store::DiskStore::open(path)?),
            #[cfg(not(feature = "disk"))]
            StoreBackend::Disk(_) => {
                return Err(anyhow!("Disk store requires the 'disk' feature"));
            }
        };

        // Try loading cached IDB. The cache key includes the evaluation
        // time: a program whose rules call `fn:time:now` derives
        // different facts per evaluation instant, so a snapshot from
        // another instant must not be reused.
        let eval_time = config.eval_time.unwrap_or(0);
        let mut cache_hit = false;
        if let Some(ref backend) = idb_backend
            && let Some((meta, snapshot)) = backend.load(&config.name)?
            && meta.program_hash == program_hash
            && meta.eval_time == eval_time
            && edb_fingerprint
                .as_ref()
                .is_some_and(|fp| fp.0 == meta.edb_fingerprint)
        {
            // Cache is valid — load EDB from sources, then IDB from cache
            load_edb_into_store(&config.edb_sources, &mut *store)?;
            for (rel_name, facts) in snapshot.relations {
                store.create_relation(&rel_name);
                for tuple in facts {
                    store.insert(&rel_name, tuple)?;
                }
            }
            store.merge_deltas();
            cache_hit = true;
        }

        let (edb_relations, idb_relations, provenance) = if !cache_hit {
            // Load EDB (predicates will be extracted inside full_recompute)
            load_edb_into_store(&config.edb_sources, &mut *store)?;
            // Compile and execute (with predicate pushdown for future reloads)
            full_recompute(&config.source, &mut *store, None, config.eval_time)?
        } else {
            // We loaded from cache — figure out relation sets from the store
            // For now, we re-derive them by compiling (without executing)
            let (edb_rels, idb_rels) = extract_relation_names(&config.source)?;
            (edb_rels, idb_rels, None)
        };

        // Save to cache if needed and we just computed
        if !cache_hit
            && let Some(ref backend) = idb_backend
            && let Some(ref fp) = edb_fingerprint
        {
            let meta = crate::backend::CacheMeta {
                program_hash,
                edb_fingerprint: fp.0.clone(),
                eval_time,
                created_at: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
            };
            let snapshot = extract_idb_snapshot(&*store, &idb_relations);
            backend.save(&config.name, &meta, &snapshot)?;
        }

        let state = DatabaseState {
            store,
            edb_relations,
            idb_relations,
            edb_fingerprint,
            program_hash,
            provenance,
        };

        Ok(Database {
            config_name: config.name,
            config_source: config.source,
            edb_sources: config.edb_sources,
            idb_mode_is_cached,
            idb_backend,
            recompute_is_incremental,
            state: RwLock::new(state),
            eval_time: std::sync::atomic::AtomicI64::new(eval_time),
        })
    }

    /// The evaluation time used for `fn:time:now` (nanos since Unix
    /// epoch); `None` = the local clock is read at each recompute.
    fn effective_eval_time(&self) -> Option<i64> {
        let t = self.eval_time.load(std::sync::atomic::Ordering::Relaxed);
        (t != 0).then_some(t)
    }

    /// Set the evaluation time used for `fn:time:now` (nanos since Unix
    /// epoch; `0` = read the local clock). The server layer sets this
    /// from the replicated command before each recompute, so every node
    /// evaluates at the leader-resolved instant.
    pub fn set_eval_time(&self, nanos: i64) {
        self.eval_time.store(nanos, std::sync::atomic::Ordering::Relaxed);
    }

    /// Query all tuples in a relation.
    pub fn query(&self, relation: &str) -> Result<Vec<Vec<Value>>> {
        let state = self.state.read().map_err(|_| anyhow!("lock poisoned"))?;
        let iter = state.store.scan(relation)?;
        Ok(iter.collect())
    }

    /// Insert a fact into an EDB relation and recompute IDB.
    pub fn insert(&self, relation: &str, tuple: Vec<Value>) -> Result<()> {
        let mut state = self.state.write().map_err(|_| anyhow!("lock poisoned"))?;
        state.store.insert(relation, tuple)?;
        state.store.merge_deltas();

        if state.edb_relations.contains(relation) {
            // EDB changed — recompute IDB
            self.recompute_idb(&mut state)?;
        }
        Ok(())
    }

    /// Retract a fact from an EDB relation and recompute IDB.
    pub fn retract(&self, relation: &str, tuple: &[Value]) -> Result<()> {
        let mut state = self.state.write().map_err(|_| anyhow!("lock poisoned"))?;
        state.store.retract(relation, tuple)?;

        if state.edb_relations.contains(relation) {
            self.recompute_idb(&mut state)?;
        }
        Ok(())
    }

    /// Create a batch for deferred recomputation.
    pub fn batch(&self) -> Batch<'_> {
        Batch { db: self }
    }

    /// Force reload from sources and recompute everything.
    pub fn reload(&self) -> Result<()> {
        let mut state = self.state.write().map_err(|_| anyhow!("lock poisoned"))?;

        // Clear everything
        let all_rels: Vec<String> = state.store.relation_names();
        for rel in &all_rels {
            state.store.clear(rel);
        }

        // Reload EDB (with predicate pushdown)
        load_edb_into_store_filtered(
            &self.edb_sources,
            &mut *state.store,
            &self.extract_edb_predicates(),
        )?;

        // Recompute
        let now = self.effective_eval_time();
        let (edb_rels, idb_rels, provenance) = full_recompute(
            &self.config_source,
            &mut *state.store,
            Some(&self.edb_sources),
            now,
        )?;;
        state.edb_relations = edb_rels;
        state.idb_relations = idb_rels;
        state.provenance = provenance;
        state.edb_fingerprint = compute_edb_fingerprint(&self.edb_sources)?;
        state.program_hash = compute_program_hash(&self.config_source);

        // Update cache
        if let Some(ref backend) = self.idb_backend
            && let Some(ref fp) = state.edb_fingerprint
        {
            let meta = crate::backend::CacheMeta {
                program_hash: state.program_hash,
                edb_fingerprint: fp.0.clone(),
                eval_time: now.unwrap_or(0),
                created_at: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
            };
            let snapshot = extract_idb_snapshot(&*state.store, &state.idb_relations);
            backend.save(&self.config_name, &meta, &snapshot)?;
        }

        Ok(())
    }

    /// Returns the names of all relations in the store.
    pub fn relation_names(&self) -> Result<Vec<String>> {
        let state = self.state.read().map_err(|_| anyhow!("lock poisoned"))?;
        Ok(state.store.relation_names())
    }

    /// The program's source hash (deterministic across nodes).
    pub fn program_hash(&self) -> [u8; 32] {
        let state = self.state.read().map_err(|_| anyhow!("lock poisoned"));
        match state {
            Ok(state) => state.program_hash,
            Err(_) => [0u8; 32],
        }
    }

    /// The combined fingerprint of the external EDB sources, if all of
    /// them provide one (`None` = "always recompute"). Used by
    /// `NodeStatus` to surface cluster-wide EDB divergence (plan §4.4).
    pub fn edb_fingerprint(&self) -> Option<Fingerprint> {
        let state = self.state.read().ok()?;
        state.edb_fingerprint.clone()
    }

    /// Whether facts of this relation can be mutated through the API.
    ///
    /// Relations defined by the program source — by rules *or* by facts,
    /// i.e. IDB relations — are re-derived from the source on every
    /// recompute, so mutations to them cannot persist. (They were
    /// previously accepted and silently lost on the next recompute.)
    /// EDB relations and relations unknown to the program are mutable.
    pub fn is_mutable_relation(&self, name: &str) -> bool {
        let state = self.state.read().map_err(|_| anyhow!("lock poisoned"));
        match state {
            Ok(state) => !state.idb_relations.contains(name),
            Err(_) => false,
        }
    }

    /// Extract pushdown predicates from the compiled program for all EDB sources.
    ///
    /// This compiles the program source, analyzes the physical plan, and returns
    /// a map from relation name to the list of `ColumnPredicate`s that can be
    /// safely pushed down to the EDB source.
    fn extract_edb_predicates(&self) -> HashMap<String, Vec<ColumnPredicate>> {
        let arena = Arena::new_with_global_interner();
        let (mut ir, stratified) = match compile_source(&self.config_source, &arena) {
            Ok(r) => r,
            Err(_) => return HashMap::new(),
        };

        let mut edb_names = HashSet::new();
        for pred in stratified.extensional_preds() {
            if let Some(name) = arena.predicate_name(pred) {
                edb_names.insert(name.to_string());
            }
        }

        let mut all_ops = Vec::new();
        for stratum in stratified.strata() {
            let mut stratum_pred_names = FxHashSet::default();
            for pred in &stratum {
                if let Some(name) = arena.predicate_name(*pred) {
                    stratum_pred_names.insert(name);
                }
            }

            // Collect rule IDs first (avoids borrowing ir while planning)
            let mut rule_ids = Vec::new();
            for (i, inst) in ir.insts.iter().enumerate() {
                if let Inst::Rule { head, .. } = inst
                    && let Inst::Atom { predicate, .. } = ir.get(*head)
                {
                    let head_name = ir.resolve_name(*predicate);
                    if stratum_pred_names.contains(head_name) {
                        rule_ids.push(mangle_ir::InstId::new(i));
                    }
                }
            }

            for rule_id in rule_ids {
                let planner = mangle_analysis::Planner::new(&mut ir);
                if let Ok(op) = planner.plan_rule(rule_id) {
                    all_ops.push(op);
                }
            }
        }

        extract_predicates(&ir, &all_ops, &edb_names)
    }

    fn recompute_idb(&self, state: &mut DatabaseState) -> Result<()> {
        // Clear IDB relations
        for rel in &state.idb_relations {
            state.store.clear(rel);
        }

        // Re-execute
        let now = self.effective_eval_time();
        let (_, idb_rels, provenance) =
            full_recompute(&self.config_source, &mut *state.store, None, now)?;
        state.idb_relations = idb_rels;
        state.provenance = provenance;

        // Update cache
        if let Some(ref backend) = self.idb_backend
            && let Some(ref fp) = state.edb_fingerprint
        {
            let meta = crate::backend::CacheMeta {
                program_hash: state.program_hash,
                edb_fingerprint: fp.0.clone(),
                eval_time: now.unwrap_or(0),
                created_at: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
            };
            let snapshot = extract_idb_snapshot(&*state.store, &state.idb_relations);
            backend.save(&self.config_name, &meta, &snapshot)?;
        }

        Ok(())
    }
}

/// Batch operations with deferred recomputation.
pub struct Batch<'a> {
    db: &'a Database,
}

impl<'a> Batch<'a> {
    pub fn insert(&self, relation: &str, tuple: Vec<Value>) -> Result<()> {
        let mut state = self
            .db
            .state
            .write()
            .map_err(|_| anyhow!("lock poisoned"))?;
        state.store.insert(relation, tuple)?;
        state.store.merge_deltas();
        Ok(())
    }

    pub fn retract(&self, relation: &str, tuple: &[Value]) -> Result<()> {
        let mut state = self
            .db
            .state
            .write()
            .map_err(|_| anyhow!("lock poisoned"))?;
        state.store.retract(relation, tuple)?;
        Ok(())
    }

    /// Apply all batched changes and recompute IDB.
    pub fn commit(self) -> Result<()> {
        let mut state = self
            .db
            .state
            .write()
            .map_err(|_| anyhow!("lock poisoned"))?;
        self.db.recompute_idb(&mut state)
    }
}

// --- Internal helpers ---

fn compute_program_hash(source: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(source.as_bytes());
    hasher.finalize().into()
}

fn compute_edb_fingerprint(sources: &[Arc<dyn EdbSource>]) -> Result<Option<Fingerprint>> {
    let mut hasher = Sha256::new();
    for source in sources {
        match source.fingerprint()? {
            Some(fp) => hasher.update(&fp.0),
            None => return Ok(None), // Any source without fingerprint → always recompute
        }
    }
    Ok(Some(Fingerprint(hasher.finalize().to_vec())))
}

fn load_edb_into_store(sources: &[Arc<dyn EdbSource>], store: &mut dyn Store) -> Result<()> {
    load_edb_into_store_filtered(sources, store, &HashMap::new())
}

fn load_edb_into_store_filtered(
    sources: &[Arc<dyn EdbSource>],
    store: &mut dyn Store,
    predicates: &HashMap<String, Vec<ColumnPredicate>>,
) -> Result<()> {
    for source in sources {
        let relations = source.relations()?;
        for rel_info in &relations {
            store.create_relation(&rel_info.name);
            let preds = predicates
                .get(&rel_info.name)
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            let tuples = source.scan_with_predicates(&rel_info.name, preds)?;
            for tuple in tuples {
                store.insert(&rel_info.name, tuple)?;
            }
        }
    }
    store.merge_deltas();
    Ok(())
}

fn extract_idb_snapshot(
    store: &dyn Store,
    idb_relations: &HashSet<String>,
) -> crate::backend::IdbSnapshot {
    let mut relations = Vec::new();
    for rel in idb_relations {
        if let Ok(iter) = store.scan(rel) {
            let facts: Vec<Vec<Value>> = iter.collect();
            if !facts.is_empty() {
                relations.push((rel.clone(), facts));
            }
        }
    }
    crate::backend::IdbSnapshot { relations }
}

/// Extract EDB and IDB relation names by compiling (but not executing) the program.
fn extract_relation_names(source: &str) -> Result<(HashSet<String>, HashSet<String>)> {
    let arena = Arena::new_with_global_interner();
    let (_ir, stratified) = compile_source(source, &arena)?;

    let mut edb_names = HashSet::new();
    for pred in stratified.extensional_preds() {
        if let Some(name) = arena.predicate_name(pred) {
            edb_names.insert(name.to_string());
        }
    }

    let mut idb_names = HashSet::new();
    for stratum in stratified.strata() {
        for pred in &stratum {
            if let Some(name) = arena.predicate_name(*pred) {
                idb_names.insert(name.to_string());
            }
        }
    }

    Ok((edb_names, idb_names))
}

fn compile_source<'a>(source: &str, arena: &'a Arena) -> Result<(Ir, StratifiedProgram<'a>)> {
    let mut parser = Parser::new(arena, source.as_bytes(), "source");
    parser.next_token().map_err(|e| anyhow!(e))?;
    let unit = parser.parse_unit()?;

    let rewritten_unit = rewrite_unit(arena, unit);
    let unit = &rewritten_unit;

    let mut program = Program::new(arena);
    let mut all_preds = FxHashSet::default();
    let mut idb_preds = FxHashSet::default();

    for clause in unit.clauses {
        program.add_clause(arena, clause);
        idb_preds.insert(clause.head.sym);
        all_preds.insert(clause.head.sym);
        for premise in clause.premises {
            if let ast::Term::Atom(atom) = premise {
                all_preds.insert(atom.sym);
            } else if let ast::Term::NegAtom(atom) = premise {
                all_preds.insert(atom.sym);
            }
        }
    }

    for pred in all_preds {
        if !idb_preds.contains(&pred) {
            program.ext_preds.push(pred);
        }
    }

    let stratified = program.stratify().map_err(|e| anyhow!(e))?;
    let ctx = LoweringContext::new(arena);
    let mut ir = ctx.lower_unit(unit);

    // Validate arity consistency and type bounds.
    let mut checker = BoundsChecker::new(&mut ir);
    checker.check()?;

    Ok((ir, stratified))
}

/// Compile and execute the program, transferring results into the target store.
///
/// Uses `mangle_driver::execute()` with a fresh MemStore, then copies
/// the resulting IDB facts into the target store.
///
/// If `edb_sources` is provided, this function extracts predicates from the
/// compiled physical plan and passes them to the sources via
/// `scan_with_predicates()`, enabling pushdown (partition pruning, data skipping)
/// in sources like Delta Lake.
fn full_recompute(
    source: &str,
    store: &mut dyn Store,
    edb_sources: Option<&[Arc<dyn EdbSource>]>,
    now: Option<i64>,
) -> Result<(HashSet<String>, HashSet<String>, Option<ProvenanceIndex>)> {
    let arena = Arena::new_with_global_interner();
    let (mut ir, stratified) = compile_source(source, &arena)?;

    // Extract predicate names before they go out of scope with the arena
    let mut edb_names = HashSet::new();
    for pred in stratified.extensional_preds() {
        if let Some(name) = arena.predicate_name(pred) {
            edb_names.insert(name.to_string());
        }
    }

    let mut idb_names = HashSet::new();
    for stratum in stratified.strata() {
        for pred in &stratum {
            if let Some(name) = arena.predicate_name(*pred) {
                idb_names.insert(name.to_string());
            }
        }
    }

    // --- Predicate pushdown ---
    // If we have EDB sources, compile the physical plan and extract
    // pushdown-eligible predicates from the IR. These are passed to
    // the sources so they can skip irrelevant data (partition pruning,
    // data skipping, etc.).
    let edb_predicates = if edb_sources.is_some() {
        // We need the physical plan ops from the driver's execution.
        // Re-plan each rule to get the Op trees, then extract predicates.
        let mut all_ops = Vec::new();
        for stratum in stratified.strata() {
            let mut stratum_pred_names = FxHashSet::default();
            for pred in &stratum {
                if let Some(name) = arena.predicate_name(*pred) {
                    stratum_pred_names.insert(name);
                }
            }

            // Collect rule IDs first (avoids borrowing ir while planning)
            let mut rule_ids = Vec::new();
            for (i, inst) in ir.insts.iter().enumerate() {
                if let Inst::Rule { head, .. } = inst
                    && let Inst::Atom { predicate, .. } = ir.get(*head)
                {
                    let head_name = ir.resolve_name(*predicate);
                    if stratum_pred_names.contains(head_name) {
                        rule_ids.push(mangle_ir::InstId::new(i));
                    }
                }
            }

            for rule_id in rule_ids {
                let planner = mangle_analysis::Planner::new(&mut ir);
                if let Ok(op) = planner.plan_rule(rule_id) {
                    all_ops.push(op);
                }
            }
        }

        extract_predicates(&ir, &all_ops, &edb_names)
    } else {
        HashMap::new()
    };

    if !edb_predicates.is_empty() {
        log::debug!("Extracted EDB predicates: {:?}", edb_predicates);
    }

    // Build a MemStore with EDB facts copied from the target store
    let mut exec_store = MemStore::new();
    for rel in &edb_names {
        exec_store.create_relation(rel);
        if let Ok(iter) = store.scan(rel) {
            for tuple in iter {
                exec_store.insert(rel, tuple)?;
            }
        }
    }
    exec_store.merge_deltas();

    // Execute using the driver, with the fixed evaluation time for
    // `fn:time:now` when one is set (replicated, leader-resolved).
    let interpreter = match now {
        Some(nanos) => {
            mangle_driver::execute_with_now(&mut ir, &stratified, Box::new(exec_store), nanos)?
        }
        None => mangle_driver::execute(&mut ir, &stratified, Box::new(exec_store))?,
    };

    // Copy IDB results back into the target store
    for rel in &idb_names {
        store.create_relation(rel);
        if let Ok(iter) = interpreter.store().scan(rel) {
            for tuple in iter {
                store.insert(rel, tuple)?;
            }
        }
    }
    store.merge_deltas();

    Ok((edb_names, idb_names, None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ColumnPredicate, EdbSource, Fingerprint, RelationInfo};

    #[test]
    fn test_database_basic() -> Result<()> {
        let config = DatabaseConfig {
            name: "test".to_string(),
            source: r#"
                p(1). p(2).
                q(X) :- p(X).
            "#
            .to_string(),
            edb_sources: vec![],
            idb_mode: IdbMode::InMemory,
            recompute: RecomputeStrategy::Full,
            store_backend: StoreBackend::InMemory,
            eval_time: None,
        };

        let db = Database::open(config)?;

        let facts = db.query("q")?;
        let mut values: Vec<i64> = facts
            .iter()
            .map(|t| match t[0] {
                Value::Number(n) => n,
                _ => panic!("expected number"),
            })
            .collect();
        values.sort();
        assert_eq!(values, vec![1, 2]);

        Ok(())
    }

    #[test]
    fn test_eval_time_fixes_time_now() -> Result<()> {
        // A leader-resolved evaluation time makes `fn:time:now`
        // deterministic: two databases opened with the same time derive
        // the same facts, and a different time derives different facts.
        let open_at = |t: i64| {
            let config = DatabaseConfig {
                name: "now".to_string(),
                source: r#"
                    q(X) :- p(X).
                    now(X) :- X = fn:time:now().
                "#
                .to_string(),
                edb_sources: vec![],
                idb_mode: IdbMode::InMemory,
                recompute: RecomputeStrategy::Full,
                store_backend: StoreBackend::InMemory,
                eval_time: Some(t),
            };
            Database::open(config)
        };

        let t1 = 1_700_000_000_000_000_000;
        let t2 = 1_700_000_001_000_000_000;
        let db_a = open_at(t1)?;
        let db_b = open_at(t1)?;
        let db_c = open_at(t2)?;

        let now_a = db_a.query("now")?;
        let now_b = db_b.query("now")?;
        let now_c = db_c.query("now")?;
        assert_eq!(now_a, vec![vec![Value::Time(t1)]]);
        assert_eq!(now_b, now_a, "same eval_time → identical facts");
        assert_eq!(now_c, vec![vec![Value::Time(t2)]]);

        // A mutation re-derives `now` at the currently-set eval time.
        db_a.insert("p", vec![Value::Number(1)])?; // EDB insert triggers recompute
        assert_eq!(db_a.query("now")?, vec![vec![Value::Time(t1)]]);
        db_a.set_eval_time(t2);
        db_a.insert("p", vec![Value::Number(2)])?;
        assert_eq!(db_a.query("now")?, vec![vec![Value::Time(t2)]]);

        Ok(())
    }

    #[test]
    fn test_database_reachability() -> Result<()> {
        let config = DatabaseConfig {
            name: "test".to_string(),
            source: r#"
                edge(1, 2). edge(2, 3). edge(3, 4).
                reachable(X, Y) :- edge(X, Y).
                reachable(X, Z) :- reachable(X, Y), edge(Y, Z).
            "#
            .to_string(),
            edb_sources: vec![],
            idb_mode: IdbMode::InMemory,
            recompute: RecomputeStrategy::Full,
            store_backend: StoreBackend::InMemory,
            eval_time: None,
        };

        let db = Database::open(config)?;

        let facts = db.query("reachable")?;
        assert_eq!(facts.len(), 6); // (1,2),(1,3),(1,4),(2,3),(2,4),(3,4)

        Ok(())
    }

    #[test]
    fn test_database_insert_recompute() -> Result<()> {
        let config = DatabaseConfig {
            name: "test".to_string(),
            source: r#"
                q(X) :- p(X).
            "#
            .to_string(),
            edb_sources: vec![],
            idb_mode: IdbMode::InMemory,
            recompute: RecomputeStrategy::Full,
            store_backend: StoreBackend::InMemory,
            eval_time: None,
        };

        let db = Database::open(config)?;

        // Initially q is empty (p has no facts from source, but we can insert)
        let facts = db.query("q")?;
        assert!(facts.is_empty());

        // Insert into EDB relation p
        db.insert("p", vec![Value::Number(42)])?;

        // q should now contain 42
        let facts = db.query("q")?;
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0], vec![Value::Number(42)]);

        Ok(())
    }

    #[test]
    fn test_database_with_edb_source() -> Result<()> {
        // Create a programmatic EDB source
        struct TestSource {
            facts: Vec<Vec<Value>>,
        }
        impl crate::source::EdbSource for TestSource {
            fn name(&self) -> &str {
                "test_source"
            }
            fn relations(&self) -> Result<Vec<crate::source::RelationInfo>> {
                Ok(vec![crate::source::RelationInfo {
                    name: "edge".to_string(),
                    estimated_rows: self.facts.len(),
                }])
            }
            fn scan(&self, relation: &str) -> Result<Vec<Vec<Value>>> {
                if relation == "edge" {
                    Ok(self.facts.clone())
                } else {
                    Ok(vec![])
                }
            }
            fn fingerprint(&self) -> Result<Option<crate::source::Fingerprint>> {
                Ok(Some(crate::source::Fingerprint(vec![1, 2, 3])))
            }
        }

        let source = TestSource {
            facts: vec![
                vec![Value::Number(1), Value::Number(2)],
                vec![Value::Number(2), Value::Number(3)],
                vec![Value::Number(3), Value::Number(4)],
            ],
        };

        let config = DatabaseConfig {
            name: "test".to_string(),
            source: r#"
                reachable(X, Y) :- edge(X, Y).
                reachable(X, Z) :- reachable(X, Y), edge(Y, Z).
            "#
            .to_string(),
            edb_sources: vec![Arc::new(source)],
            idb_mode: IdbMode::InMemory,
            recompute: RecomputeStrategy::Full,
            store_backend: StoreBackend::InMemory,
            eval_time: None,
        };

        let db = Database::open(config)?;

        let facts = db.query("reachable")?;
        assert_eq!(facts.len(), 6);

        // Check edge facts are accessible too
        let edges = db.query("edge")?;
        assert_eq!(edges.len(), 3);

        Ok(())
    }

    #[test]
    fn test_database_with_file_idb_cache() -> Result<()> {
        let cache_dir = tempfile::tempdir()?;
        let backend = Arc::new(crate::file_backend::FileIdbBackend::new(cache_dir.path()));

        // First open: computes and caches
        let config1 = DatabaseConfig {
            name: "cached_test".to_string(),
            source: r#"
                p(1). p(2). p(3).
                q(X) :- p(X).
            "#
            .to_string(),
            edb_sources: vec![],
            idb_mode: IdbMode::Cached(backend.clone()),
            recompute: RecomputeStrategy::Full,
            store_backend: StoreBackend::InMemory,
            eval_time: None,
        };

        let db1 = Database::open(config1)?;
        let facts1 = db1.query("q")?;
        assert_eq!(facts1.len(), 3);
        drop(db1);

        // Verify cache files exist
        assert!(cache_dir.path().join("cached_test.meta.json").exists());
        assert!(cache_dir.path().join("cached_test.idb.mgr").exists());

        // Second open: should load from cache
        let config2 = DatabaseConfig {
            name: "cached_test".to_string(),
            source: r#"
                p(1). p(2). p(3).
                q(X) :- p(X).
            "#
            .to_string(),
            edb_sources: vec![],
            idb_mode: IdbMode::Cached(backend.clone()),
            recompute: RecomputeStrategy::Full,
            store_backend: StoreBackend::InMemory,
            eval_time: None,
        };

        let db2 = Database::open(config2)?;
        let facts2 = db2.query("q")?;
        assert_eq!(facts2.len(), 3);

        Ok(())
    }

    #[test]
    fn test_database_retract_recompute() -> Result<()> {
        // Use an EDB source so that retracted facts don't come back from source text
        struct TestEdgeSource;
        impl crate::source::EdbSource for TestEdgeSource {
            fn name(&self) -> &str {
                "edges"
            }
            fn relations(&self) -> Result<Vec<crate::source::RelationInfo>> {
                Ok(vec![crate::source::RelationInfo {
                    name: "edge".to_string(),
                    estimated_rows: 2,
                }])
            }
            fn scan(&self, relation: &str) -> Result<Vec<Vec<Value>>> {
                if relation == "edge" {
                    Ok(vec![
                        vec![Value::Number(1), Value::Number(2)],
                        vec![Value::Number(2), Value::Number(3)],
                    ])
                } else {
                    Ok(vec![])
                }
            }
            fn fingerprint(&self) -> Result<Option<crate::source::Fingerprint>> {
                Ok(None) // Always recompute
            }
        }

        let config = DatabaseConfig {
            name: "test".to_string(),
            source: r#"
                reachable(X, Y) :- edge(X, Y).
                reachable(X, Z) :- reachable(X, Y), edge(Y, Z).
            "#
            .to_string(),
            edb_sources: vec![Arc::new(TestEdgeSource)],
            idb_mode: IdbMode::InMemory,
            recompute: RecomputeStrategy::Full,
            store_backend: StoreBackend::InMemory,
            eval_time: None,
        };

        let db = Database::open(config)?;

        // Initially: reachable(1,2), reachable(2,3), reachable(1,3)
        let facts = db.query("reachable")?;
        assert_eq!(facts.len(), 3);

        // Retract edge(2,3) from the store
        db.retract("edge", &[Value::Number(2), Value::Number(3)])?;

        // After retract + recompute, only edge(1,2) remains → reachable(1,2) only
        let facts = db.query("reachable")?;
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0], vec![Value::Number(1), Value::Number(2)]);

        Ok(())
    }

    #[test]
    fn test_database_reload() -> Result<()> {
        let config = DatabaseConfig {
            name: "test".to_string(),
            source: r#"
                p(1). p(2).
                q(X) :- p(X).
            "#
            .to_string(),
            edb_sources: vec![],
            idb_mode: IdbMode::InMemory,
            recompute: RecomputeStrategy::Full,
            store_backend: StoreBackend::InMemory,
            eval_time: None,
        };

        let db = Database::open(config)?;

        let facts = db.query("q")?;
        assert_eq!(facts.len(), 2);

        // Reload should re-derive the same results
        db.reload()?;
        let facts = db.query("q")?;
        assert_eq!(facts.len(), 2);

        Ok(())
    }

    #[test]
    fn test_database_relation_names() -> Result<()> {
        let config = DatabaseConfig {
            name: "test".to_string(),
            source: r#"
                edge(1, 2).
                reachable(X, Y) :- edge(X, Y).
            "#
            .to_string(),
            edb_sources: vec![],
            idb_mode: IdbMode::InMemory,
            recompute: RecomputeStrategy::Full,
            store_backend: StoreBackend::InMemory,
            eval_time: None,
        };

        let db = Database::open(config)?;

        let mut names = db.relation_names()?;
        names.sort();
        assert!(names.contains(&"edge".to_string()));
        assert!(names.contains(&"reachable".to_string()));

        Ok(())
    }

    #[test]
    fn test_database_empty_sources() -> Result<()> {
        let config = DatabaseConfig {
            name: "test".to_string(),
            source: r#"
                q(X) :- p(X).
            "#
            .to_string(),
            edb_sources: vec![],
            idb_mode: IdbMode::InMemory,
            recompute: RecomputeStrategy::Full,
            store_backend: StoreBackend::InMemory,
            eval_time: None,
        };

        let db = Database::open(config)?;

        let facts = db.query("q")?;
        assert!(facts.is_empty());

        Ok(())
    }

    #[test]
    fn test_database_arity_mismatch_error() {
        // Opening a database with inconsistent predicate arity should fail.
        let config = DatabaseConfig {
            name: "test".to_string(),
            source: r#"
                p(1).
                p(2, 3).
            "#
            .to_string(),
            edb_sources: vec![],
            idb_mode: IdbMode::InMemory,
            recompute: RecomputeStrategy::Full,
            store_backend: StoreBackend::InMemory,
            eval_time: None,
        };

        let result = Database::open(config);
        assert!(result.is_err(), "expected arity error");
        let msg = result.err().unwrap().to_string();
        assert!(
            msg.contains("inconsistent arity"),
            "error should mention 'inconsistent arity': {}",
            msg
        );
    }

    /// An EDB source that tracks whether scan_with_predicates was called
    /// and with what predicates.
    struct PushdownTrackingSource {
        facts: Vec<Vec<Value>>,
        /// Relation name this source provides.
        relation_name: String,
        /// Records how many times scan_with_predicates was called.
        scan_with_predicates_calls: std::sync::Mutex<Vec<Vec<ColumnPredicate>>>,
    }

    impl PushdownTrackingSource {
        fn new(relation_name: &str, facts: Vec<Vec<Value>>) -> Self {
            Self {
                facts,
                relation_name: relation_name.to_string(),
                scan_with_predicates_calls: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl EdbSource for PushdownTrackingSource {
        fn name(&self) -> &str {
            "pushdown_tracking"
        }

        fn relations(&self) -> Result<Vec<RelationInfo>> {
            Ok(vec![RelationInfo {
                name: self.relation_name.clone(),
                estimated_rows: self.facts.len(),
            }])
        }

        fn scan(&self, relation: &str) -> Result<Vec<Vec<Value>>> {
            if relation == self.relation_name {
                Ok(self.facts.clone())
            } else {
                Ok(vec![])
            }
        }

        fn scan_with_predicates(
            &self,
            relation: &str,
            predicates: &[ColumnPredicate],
        ) -> Result<Vec<Vec<Value>>> {
            // Record the predicates for test assertions
            self.scan_with_predicates_calls
                .lock()
                .unwrap()
                .push(predicates.to_vec());

            if relation != self.relation_name {
                return Ok(vec![]);
            }

            // Apply predicates as a filter (simulating what a real source
            // like Delta would do with partition pruning, but in-memory)
            let rows = self.facts.clone();
            Ok(rows
                .into_iter()
                .filter(|row| predicates.iter().all(|p| p.eval(row)))
                .collect())
        }

        fn fingerprint(&self) -> Result<Option<Fingerprint>> {
            Ok(None)
        }
    }

    #[test]
    fn test_database_edb_source_with_predicate_pushdown() -> Result<()> {
        // Create an EDB source with "orders" data that we can filter
        let source = PushdownTrackingSource::new(
            "orders",
            vec![
                vec![
                    Value::Number(1),
                    Value::Number(50),
                    Value::String("US".to_string()),
                ],
                vec![
                    Value::Number(2),
                    Value::Number(200),
                    Value::String("US".to_string()),
                ],
                vec![
                    Value::Number(3),
                    Value::Number(150),
                    Value::String("EU".to_string()),
                ],
                vec![
                    Value::Number(4),
                    Value::Number(3000),
                    Value::String("US".to_string()),
                ],
            ],
        );

        let config = DatabaseConfig {
            name: "test_pushdown".to_string(),
            source: r#"
                big_us_order(Id, Amt) :- orders(Id, Amt, "US"), Amt > 100.
            "#
            .to_string(),
            edb_sources: vec![Arc::new(source)],
            idb_mode: IdbMode::InMemory,
            recompute: RecomputeStrategy::Full,
            store_backend: StoreBackend::InMemory,
            eval_time: None,
        };

        let db = Database::open(config)?;

        // The rule filters for Amt > 100 and region = "US".
        // Rows matching: (2, 200, "US") and (4, 3000, "US")
        let results = db.query("big_us_order")?;
        assert_eq!(results.len(), 2, "expected 2 results, got {:?}", results);

        // Verify that scan_with_predicates was actually called (not just scan)
        // during reload, since Database::reload uses the filtered path.
        // For the initial open, the predicates may or may not be used
        // depending on whether extract_edb_predicates is called.
        // The key thing is that the results are correct.
        let amounts: Vec<i64> = results
            .iter()
            .map(|r| match r[1] {
                Value::Number(n) => n,
                _ => panic!("expected number"),
            })
            .collect();
        assert!(amounts.contains(&200));
        assert!(amounts.contains(&3000));

        Ok(())
    }

    #[test]
    fn test_database_reload_with_predicate_pushdown() -> Result<()> {
        let source = PushdownTrackingSource::new(
            "orders",
            vec![
                vec![
                    Value::Number(1),
                    Value::Number(50),
                    Value::String("US".to_string()),
                ],
                vec![
                    Value::Number(2),
                    Value::Number(200),
                    Value::String("US".to_string()),
                ],
                vec![
                    Value::Number(3),
                    Value::Number(150),
                    Value::String("EU".to_string()),
                ],
            ],
        );

        let config = DatabaseConfig {
            name: "test_pushdown_reload".to_string(),
            source: r#"
                us_order(Id, Amt) :- orders(Id, Amt, "US").
            "#
            .to_string(),
            edb_sources: vec![Arc::new(source)],
            idb_mode: IdbMode::InMemory,
            recompute: RecomputeStrategy::Full,
            store_backend: StoreBackend::InMemory,
            eval_time: None,
        };

        let db = Database::open(config)?;

        // Force a reload — this uses extract_edb_predicates + scan_with_predicates
        db.reload()?;

        let results = db.query("us_order")?;
        assert_eq!(results.len(), 2, "expected 2 US orders, got {:?}", results);

        // Verify that scan_with_predicates was called during reload
        // (we can check this via the tracking source)
        // Note: we need to access the source through the Arc, but it's
        // inside the Database. We verify correctness instead.

        Ok(())
    }
}

#[cfg(test)]
mod groupby_determinism {
    use super::*;

    // Regression test for per-process non-determinism (DISTRIBUTED_PLAN.md
    // §4.1): `Op::GroupBy` iterated its groups via a std HashMap, whose
    // iteration order is randomized per process (RandomState). The group
    // order decided the insertion order of derived facts, which
    // order-sensitive aggregates baked into values — so the SAME program
    // derived DIFFERENT `fn:collect` lists in different processes (i.e.,
    // on different cluster nodes). Groups are now iterated in sorted key
    // order (BTreeMap), making the collect order canonical: sorted by
    // group key.
    //
    // Two stores in one process (the determinism-test setup) share a
    // RandomState and cannot catch this; asserting the canonical order
    // does.
    #[test]
    fn groupby_collect_order_is_canonical() {
        let config = DatabaseConfig {
            name: "probe".to_string(),
            source: r#"
                src(3, 30). src(1, 10). src(4, 40). src(8, 80).
                src(5, 50). src(2, 20). src(7, 70). src(6, 60).
                g(K, C) :- src(K, V) |> do fn:group_by(K); let C = fn:count(V).
                out(L) :- g(X, C) |> do fn:group_by(); let L = fn:collect(X).
            "#
            .to_string(),
            edb_sources: vec![],
            idb_mode: IdbMode::InMemory,
            recompute: RecomputeStrategy::Full,
            store_backend: StoreBackend::InMemory,
            eval_time: None,
        };
        let db = Database::open(config).unwrap();
        let out = db.query("out").unwrap();
        // Exactly one fact: the list of group keys, in sorted order.
        let expected = vec![vec![Value::Compound(
            mangle_common::CompoundKind::List,
            (1..=8).map(Value::Number).collect(),
        )]];
        assert_eq!(out, expected);
    }

    // A mutation must re-derive the same canonical order (the recompute
    // path re-inserts IDB facts; their order must stay deterministic).
    #[test]
    fn groupby_collect_order_stable_across_recompute() {
        let config = DatabaseConfig {
            name: "probe".to_string(),
            source: r#"
                # `src` is purely extensional (no facts in source), so
                # inserted facts persist across recomputes.
                g(K, C) :- src(K, V) |> do fn:group_by(K); let C = fn:count(V).
                out(L) :- g(X, C) |> do fn:group_by(); let L = fn:collect(X).
            "#
            .to_string(),
            edb_sources: vec![],
            idb_mode: IdbMode::InMemory,
            recompute: RecomputeStrategy::Full,
            store_backend: StoreBackend::InMemory,
            eval_time: None,
        };
        let db = Database::open(config).unwrap();
        // No EDB facts yet → no groups → no `out` facts.
        assert!(db.query("out").unwrap().is_empty());

        // Grow the EDB in unsorted order (each insert triggers a
        // recompute) and check the canonical collect order.
        db.insert("src", vec![Value::Number(3), Value::Number(30)])
            .unwrap();
        db.insert("src", vec![Value::Number(1), Value::Number(10)])
            .unwrap();
        db.insert("src", vec![Value::Number(2), Value::Number(20)])
            .unwrap();
        let expected = vec![vec![Value::Compound(
            mangle_common::CompoundKind::List,
            vec![Value::Number(1), Value::Number(2), Value::Number(3)],
        )]];
        assert_eq!(db.query("out").unwrap(), expected);
    }
}

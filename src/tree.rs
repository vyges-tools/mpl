// SPDX-License-Identifier: Apache-2.0
//! Building the physical hierarchy from the logical one.
//!
//! Upstream: `ClusteringEngine::createRoot`, `createCluster` (both overloads), `createFlatCluster`,
//! `addModuleLeafInstsToCluster`, `setClusterMetrics`, `incorporateNewCluster`.
//!
//! 🔑 **A cluster is not a module.** A module that contributes nothing gets no cluster at all, and
//! the instances a module owns directly become a separate *glue logic* cluster rather than staying
//! with the module's children. Both rules change the tree's shape, and therefore the placement.

use crate::cluster::{Cluster, ClusterId, ClusterType};
use crate::design::{is_ignored_inst, Design, ModuleMetrics};
use crate::flatpart::{FlatPartitioner, PartitionCall};
use std::collections::BTreeSet;

/// Builds the tree, handing out ids in creation order.
///
/// ⚠️ **Ids are assigned on incorporation, in creation order**, and that order is observable: it
/// decides tie-breaks and the sequence the annealer later sees. Creating clusters in a different
/// order is a different algorithm.
pub struct TreeBuilder<'a> {
    design: &'a Design,
    /// Metrics per module index, computed once.
    module_metrics: Vec<ModuleMetrics>,
    next_id: ClusterId,
    /// Upstream `id_to_cluster`'s keys: every cluster alive now.
    live: BTreeSet<ClusterId>,
    /// Upstream `inst_to_cluster_id`, updated at the reference's own `updateInstancesAssociation`
    /// sites. ⚠️ Read only by the flat-cluster split; later stages rebuild theirs by walking.
    inst_to_cluster: Vec<Option<ClusterId>>,
    /// The IO clusters, for the merge's `isIOCluster` on any cluster id.
    io: BTreeSet<ClusterId>,
    /// `None`: a large flat cluster is reported, not split.
    flat: Option<FlatSplit<'a>>,
}

/// What splitting a large flat cluster needs beyond the tree.
pub struct FlatSplit<'a> {
    pub nets: &'a [crate::netlist::DbNet],
    pub bterm_to_cluster: Vec<Option<ClusterId>>,
    pub large_net_threshold: usize,
    /// With IO pads, the pads carry the connectivity and block ports are ignored (`buildNet`).
    pub design_has_io_pads: bool,
    pub dbu_per_micron: i32,
    pub partitioner: &'a mut dyn FlatPartitioner,
    /// Every partitioner call made, in order, answered or not.
    pub calls: Vec<PartitionCall>,
}

/// Why a large flat cluster was not split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlatRefusal {
    /// The partitioner gave no answer.
    Unavailable(ClusterId, String),
    /// An upstream error, by its MPL code.
    Mpl(crate::options::MplError),
    /// Input upstream would have thrown on.
    Error(String),
}

impl<'a> TreeBuilder<'a> {
    pub fn new(design: &'a Design, module_metrics: Vec<ModuleMetrics>) -> Self {
        Self {
            design,
            module_metrics,
            next_id: 0,
            live: BTreeSet::new(),
            inst_to_cluster: vec![None; design.instances.len()],
            io: BTreeSet::new(),
            flat: None,
        }
    }

    /// Split large flat clusters with this context's partitioner instead of reporting them.
    pub fn with_flat_split(mut self, flat: FlatSplit<'a>) -> Self {
        self.flat = Some(flat);
        self
    }

    /// The partitioner calls made so far.
    pub fn take_partition_calls(&mut self) -> Vec<PartitionCall> {
        self.flat.as_mut().map(|f| std::mem::take(&mut f.calls)).unwrap_or_default()
    }

    /// Clusters made outside the builder (the IO clusters) join the live set; a pad joins its
    /// cluster as upstream's `createIOPadCluster` maps it.
    pub fn register_clusters(&mut self, ids: impl IntoIterator<Item = ClusterId>, pads: &[(usize, ClusterId)]) {
        let ids: Vec<ClusterId> = ids.into_iter().collect();
        self.io.extend(ids.iter().copied());
        self.live.extend(ids);
        for &(pad, id) in pads {
            self.inst_to_cluster[pad] = Some(id);
        }
    }

    /// Every id taken is incorporated at once, so it is live from here.
    fn take_id(&mut self) -> ClusterId {
        let id = self.next_id;
        self.next_id += 1;
        self.live.insert(id);
        id
    }

    /// Upstream `updateInstancesAssociation(Cluster*)`: this cluster alone, not its children.
    pub fn update_instances_association(&mut self, cluster: &Cluster) {
        associate_one(cluster, self.design, &mut self.inst_to_cluster);
    }

    /// The root: owns the top module and nothing else.
    ///
    /// ⚠️ Upstream maps every instance to `id_` AFTER the root took its id — so to the NEXT id,
    /// not the root's. Kept as the reference has it; only an instance no later cluster claims
    /// would ever show it.
    pub fn create_root(&mut self) -> Cluster {
        let id = self.take_id();
        self.inst_to_cluster.fill(Some(id + 1));
        let mut root = Cluster::new(id, "root");
        root.db_modules.push(self.design.top);
        root.metrics = to_cluster_metrics(self.module_metrics[self.design.top]);
        root
    }

    /// One cluster for a child module.
    ///
    /// ⚠️ **A module whose metrics are empty gets NO cluster.** "Empty" counts instances only —
    /// a module holding nothing but ignored cells (pads, covers, end-caps) has zero counts and is
    /// skipped, even though its area is not zero.
    pub fn create_cluster_for_module(&mut self, module: usize) -> Option<Cluster> {
        if self.module_metrics[module].num_macro == 0
            && self.module_metrics[module].num_std_cell == 0
        {
            return None;
        }
        let id = self.take_id();
        // 🔑 Named by the module's HIERARCHICAL name, so two modules with the same leaf name in
        // different branches do not collide.
        let mut c = Cluster::new(id, self.design.modules[module].hierarchical_name.clone());
        c.db_modules.push(module);
        c.metrics = to_cluster_metrics(self.module_metrics[module]);
        self.update_instances_association(&c);
        Some(c)
    }

    /// The *glue logic* cluster: a module's own instances, separated from its child modules.
    ///
    /// 🔑 Named `(<parent name>)_glue_logic` — the parentheses are upstream's and they nest, so a
    /// deep hierarchy produces names like `((root)_glue_logic_0_1)_glue_logic_1_0`.
    ///
    /// ⚠️ **Returns `None` when the module owns no unignored instances.** Upstream builds the
    /// cluster, finds it empty and drops it. A cluster that exists with no leaves would take an
    /// id, occupy a slot in the tree and contribute nothing.
    pub fn create_flat_cluster(&mut self, module: usize, parent_name: &str) -> Option<Cluster> {
        let mut c = Cluster::new(0, format!("({parent_name})_glue_logic"));
        self.add_module_leaf_insts(&mut c, module);
        if c.leaf_std_cells.is_empty() && c.leaf_macros.is_empty() {
            return None;
        }
        c.id = self.take_id();
        self.update_instances_association(&c);
        self.set_cluster_metrics(&mut c);
        Some(c)
    }

    /// The other glue overload: move a cluster's OWN leaves into a child of itself.
    ///
    /// ⚠️ Unlike [`create_flat_cluster`], this one is created unconditionally — upstream calls it
    /// only after checking the parent has leaves.
    pub fn create_glue_from_leaves(&mut self, parent: &Cluster) -> Cluster {
        let id = self.take_id();
        let mut c = Cluster::new(id, format!("({})_glue_logic", parent.name));
        c.leaf_std_cells = parent.leaf_std_cells.clone();
        c.leaf_macros = parent.leaf_macros.clone();
        self.update_instances_association(&c);
        self.set_cluster_metrics(&mut c);
        c
    }

    /// Add a module's directly-owned instances as leaves.
    ///
    /// 🔑 Ignored instances are skipped, and everything else is filed by `is_block`: a macro goes
    /// to `leaf_macros`, anything else to `leaf_std_cells`. ⚠️ **Only the module's OWN instances** —
    /// this does not descend into child modules, which get their own clusters.
    pub fn add_module_leaf_insts(&self, cluster: &mut Cluster, module: usize) {
        for &i in &self.design.modules[module].insts {
            let inst = &self.design.instances[i];
            if is_ignored_inst(inst) {
                continue;
            }
            if inst.is_block {
                cluster.leaf_macros.push(i);
            } else {
                cluster.leaf_std_cells.push(i);
            }
        }
    }

    /// A cluster's metrics: its own leaves, **plus** the metrics of every module it holds.
    ///
    /// ⚠️ Both parts, not either. A cluster can hold loose leaves and a module at once, and
    /// counting only one of them understates it.
    pub fn set_cluster_metrics(&self, cluster: &mut Cluster) {
        let mut m = crate::cluster::Metrics::default();
        for &i in &cluster.leaf_std_cells {
            m.num_std_cell += 1;
            m.std_cell_area += self.design.instances[i].bbox.area();
        }
        for &i in &cluster.leaf_macros {
            m.num_macro += 1;
            m.macro_area += self.design.instances[i].bbox.area();
        }
        for &module in &cluster.db_modules {
            m.num_std_cell += self.module_metrics[module].num_std_cell;
            m.num_macro += self.module_metrics[module].num_macro;
            m.std_cell_area += self.module_metrics[module].std_cell_area;
            m.macro_area += self.module_metrics[module].macro_area;
        }
        cluster.metrics = m;
    }

    /// Every macro becomes its own cluster. Upstream `treatEachMacroAsSingleCluster`, used when
    /// the design has no standard cells at all.
    ///
    /// ⚠️ Walks the **top module's** instances, and skips ignored ones.
    pub fn one_cluster_per_macro(&mut self) -> Vec<Cluster> {
        let mut out = Vec::new();
        for &i in &self.design.modules[self.design.top].insts {
            let inst = &self.design.instances[i];
            if is_ignored_inst(inst) || !inst.is_block {
                continue;
            }
            let id = self.take_id();
            let mut c = Cluster::new(id, inst.name.clone());
            c.leaf_macros.push(i);
            // 🔑 Typed HardMacro here, which MASKS its standard-cell count to zero downstream.
            c.cluster_type = ClusterType::HardMacro;
            c.metrics = crate::cluster::Metrics {
                num_std_cell: 0,
                num_macro: 1,
                std_cell_area: 0,
                macro_area: inst.bbox.area(),
            };
            out.push(c);
        }
        out
    }

    pub fn next_id(&self) -> ClusterId {
        self.next_id
    }

    /// Resume id allocation from `id`. ⚠️ Used after IO clusters have taken their ids, so macro
    /// clusters continue the sequence rather than colliding with them.
    pub fn with_next_id(mut self, id: ClusterId) -> Self {
        self.next_id = id;
        self
    }
}

fn to_cluster_metrics(m: ModuleMetrics) -> crate::cluster::Metrics {
    crate::cluster::Metrics {
        num_std_cell: m.num_std_cell,
        num_macro: m.num_macro,
        std_cell_area: m.std_cell_area,
        macro_area: m.macro_area,
    }
}

/// Metrics for every module, indexed by module.
pub fn all_module_metrics(
    design: &Design,
    placement_area: &crate::design::Rect,
) -> (Vec<ModuleMetrics>, Vec<crate::design::FixedInstanceInArea>) {
    let mut errors = Vec::new();
    let metrics = (0..design.modules.len())
        .map(|m| crate::design::compute_module_metrics(design, m, placement_area, &mut Vec::new()))
        .collect();
    // Errors are collected once, from the top, so a shared submodule is not reported twice.
    crate::design::compute_module_metrics(design, design.top, placement_area, &mut errors);
    (metrics, errors)
}

/// What `break_cluster` did beyond reshaping the tree.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BreakOutcome {
    /// Every small-children merge this break ran, `(parent, report)` in the order they ran —
    /// the recursive breaks' first, as each finishes before its parent merges.
    pub merges: Vec<(ClusterId, crate::merge::MergeReport)>,
}

impl crate::merge::MergeCtx for TreeBuilder<'_> {
    fn rebuild_connections(&mut self) -> crate::netlist::Connections {
        // ℹ️ Without a flat-split context there is no netlist: no connections, so only dust can
        // merge. Every engine path supplies one; this is for tree-only tests.
        let Some(flat) = self.flat.as_ref() else { return crate::netlist::Connections::new() };
        let assoc = &self.inst_to_cluster;
        let bterm = &flat.bterm_to_cluster;
        crate::netlist::build_connections(
            flat.nets,
            self.design,
            &|i| assoc.get(i).copied().flatten(),
            &|b| bterm.get(b).copied().flatten(),
            flat.design_has_io_pads,
            flat.large_net_threshold,
        )
    }

    fn is_io_cluster(&self, id: ClusterId) -> bool {
        self.io.contains(&id)
    }

    fn merged(&mut self, receiver: &mut Cluster, incomer: ClusterId, incomer_dissolved: bool) {
        if incomer_dissolved {
            self.live.remove(&incomer);
        }
        self.update_instances_association(receiver);
        self.set_cluster_metrics(receiver);
    }
}

impl TreeBuilder<'_> {
    /// Upstream `ClusteringEngine::breakCluster`: split one cluster into children.
    ///
    /// ⚠️ **`is_root` is a real behavioural switch, not bookkeeping.** A flat module at the root
    /// gets a glue-logic CHILD; the same flat module anywhere else is absorbed INTO its own
    /// cluster, which then stops being a module cluster at all. Same input, different tree.
    pub fn break_cluster(
        &mut self,
        parent: &mut Cluster,
        is_root: bool,
        max_std_cell: i32,
        max_macro: i32,
        min_std_cell: i32,
        min_macro: i32,
    ) -> BreakOutcome {
        // Nothing to split.
        //
        // ℹ️ **An optimisation, not a behaviour** — and mutation testing proved it. `is_empty`
        // means no leaves AND no modules, so the logical-module branch cannot match (it needs
        // exactly one module) and the merged branch has nothing to iterate and no leaves to turn
        // into glue. Removing this early return changes no output, here or upstream. It is kept
        // because upstream has it, and flagged so nobody writes a test that cannot fail.
        if parent.is_empty() {
            return BreakOutcome::default();
        }

        if parent.corresponds_to_logical_module() {
            let module = parent.db_modules[0];

            // A module with no child modules: the hierarchy has nothing left to split on.
            if self.design.modules[module].children.is_empty() {
                if is_root {
                    // 🔑 At the root the glue becomes a CHILD, so the root keeps its module and
                    // gains one cluster holding the instances.
                    let name = parent.name.clone();
                    if let Some(c) = self.create_flat_cluster(module, &name) {
                        parent.children.push(c);
                    }
                } else {
                    // 🔑 Anywhere else the instances are absorbed INTO this cluster and the
                    // module reference is dropped -- it becomes a leaf-holding cluster, which is
                    // what later makes it a candidate for flat partitioning.
                    self.add_module_leaf_insts(parent, module);
                    parent.db_modules.clear();
                    self.update_instances_association(parent);
                }
                return BreakOutcome::default();
            }

            // Otherwise: one cluster per child module, THEN the parent's own instances as glue.
            // ⚠️ The order matters -- the glue cluster's id follows the child modules'.
            for i in 0..self.design.modules[module].children.len() {
                let child_module = self.design.modules[module].children[i];
                if let Some(c) = self.create_cluster_for_module(child_module) {
                    parent.children.push(c);
                }
            }
            let name = parent.name.clone();
            if let Some(c) = self.create_flat_cluster(module, &name) {
                parent.children.push(c);
            }
        } else {
            // A cluster built by merging: it may hold several modules and loose instances.
            for i in 0..parent.db_modules.len() {
                let module = parent.db_modules[i];
                if let Some(c) = self.create_cluster_for_module(module) {
                    parent.children.push(c);
                }
            }
            // ⚠️ The parent's leaves are COPIED into a glue child and deliberately not cleared
            // here; the instance-to-cluster mapping is rebuilt afterwards and settles ownership.
            if !parent.leaf_std_cells.is_empty() || !parent.leaf_macros.is_empty() {
                let glue = self.create_glue_from_leaves(parent);
                parent.children.push(glue);
            }
        }

        let mut outcome = BreakOutcome::default();
        // Recurse into children that still hold a module AND are too big.
        //
        // ⛔ **The module check is what makes this recursion TERMINATE.** It reads like a mere
        // "nothing to split on", and it is not: a cluster with no module takes the merged branch
        // below, which copies its own leaves into a new glue child — a child with the same leaves,
        // no module, and the same size. Recursing into that regenerates it forever.
        //
        // Measured: removing this condition overflows the stack. A child with no module is left
        // for flat partitioning, which is also exactly where stage 1 refuses.
        // ⚠️ So it is skipped **however large it is** — size is not the deciding factor here.
        for child in &mut parent.children {
            if !child.db_modules.is_empty()
                && crate::cluster::should_break(child, max_std_cell, max_macro)
            {
                let nested =
                    self.break_cluster(child, false, max_std_cell, max_macro, min_std_cell, min_macro);
                outcome.merges.extend(nested.merges);
            }
        }

        // The small ones, in child order, merged where they can be — then the association.
        let small: Vec<ClusterId> = parent
            .children
            .iter()
            .filter(|c| crate::cluster::is_merge_candidate(c, min_std_cell, min_macro))
            .map(|c| c.id)
            .collect();
        let merge = crate::merge::merge_children_below_thresholds(
            parent,
            small,
            self,
            min_std_cell,
            min_macro,
            max_std_cell,
            max_macro,
        );
        self.update_instances_association(parent);
        outcome.merges.push((parent.id, merge));
        outcome
    }
}

/// What one `multilevel_autocluster` descent produced.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AutoclusterOutcome {
    /// Clusters that need TritonPart. ⛔ **Stage 1 refuses on a non-empty list.**
    pub needs_partitioning: Vec<ClusterId>,
    /// Every small-children merge, `(parent, report)`, in the order they ran.
    pub merges: Vec<(ClusterId, crate::merge::MergeReport)>,
    /// Cluster ids dissolved by the level collapse, so the id map can be pruned.
    pub dissolved: Vec<ClusterId>,
    /// ⛔ The first flat split that could not be made. The walk stops there.
    pub refused: Option<FlatRefusal>,
}

impl AutoclusterOutcome {
    fn absorb(&mut self, other: AutoclusterOutcome) {
        self.needs_partitioning.extend(other.needs_partitioning);
        self.merges.extend(other.merges);
        self.dissolved.extend(other.dissolved);
        if self.refused.is_none() {
            self.refused = other.refused;
        }
    }
}

impl TreeBuilder<'_> {
    /// Upstream `ClusteringEngine::multilevelAutocluster`, the descent that drives `breakCluster`.
    ///
    /// 🔑 **The `else` branch recurses on the SAME cluster with the level incremented — not on its
    /// children.** That is how the walk descends a level without splitting anything, and it
    /// terminates only because `level >= max_level` returns. Recursing on the children there — the
    /// obvious reading — would skip levels entirely and build a different tree.
    ///
    /// ⚠️ **`force_split_root` is computed only at level 0**, and against the LEAF maximum
    /// (`base_max_std_cell / ratio^(max_level - 1)`), not the current level's. A root already
    /// smaller than a leaf is split anyway, because leaving it whole hands the placer one cluster.
    #[allow(clippy::too_many_arguments)]
    pub fn multilevel_autocluster(
        &mut self,
        parent: &mut Cluster,
        is_root: bool,
        level: i32,
        base: crate::thresholds::Thresholds,
        max_level: i32,
        cluster_size_ratio: f32,
    ) -> AutoclusterOutcome {
        let mut outcome = AutoclusterOutcome::default();

        // Only at the top, and against the LEAF maximum rather than this level's.
        let force_split_root = if level == 0 {
            let leaf_max_std_cell =
                (base.max_std_cell as f64 / (cluster_size_ratio as f64).powi(max_level - 1)) as i32;
            parent.num_std_cell() < leaf_max_std_cell
        } else {
            false
        };

        if level >= max_level {
            return outcome;
        }

        // ⚠️ The level is incremented BEFORE the thresholds are computed, so the first descent
        // already uses level 1's thresholds rather than the base ones.
        let level = level + 1;
        let t = crate::thresholds::update_size_thresholds(base, level, cluster_size_ratio);

        if force_split_root || crate::cluster::should_break(parent, t.max_std_cell, t.max_macro) {
            let breaks = self.break_cluster(
                parent,
                is_root,
                t.max_std_cell,
                t.max_macro,
                t.min_std_cell,
                t.min_macro,
            );
            // ⛔ An impossible merge is `logger_->critical` upstream — the run ends there.
            let impossible = breaks.merges.iter().flat_map(|(_, r)| r.impossible.iter()).next().cloned();
            outcome.merges.extend(breaks.merges);
            if let Some(e) = impossible {
                outcome.refused = Some(FlatRefusal::Mpl(e.to_mpl_error()));
                return outcome;
            }

            let sub = crate::cluster::update_sub_tree(parent, t.max_std_cell, t.max_macro);
            for id in &sub.dissolved {
                self.live.remove(id);
            }
            outcome.dissolved.extend(sub.dissolved);
            if self.flat.is_none() {
                outcome.needs_partitioning.extend(sub.needs_partitioning);
            } else {
                // 🔑 The end of upstream's `updateSubTree`: each child of the collapse — the list
                // as it stood, not the halves appended while splitting — split if large and flat.
                for i in 0..parent.children.len() {
                    if crate::cluster::is_large_flat_cluster(&parent.children[i], t.max_std_cell, t.max_macro) {
                        if let Err(e) = self.break_large_flat_cluster(&mut parent.children, i, t.max_std_cell, t.max_macro) {
                            outcome.refused = Some(e);
                            return outcome;
                        }
                    }
                }
            }

            for child in &parent.children {
                self.update_instances_association(child);
            }

            for child in &mut parent.children {
                // ⚠️ Children are never the root, whatever the parent was.
                let child_outcome = self.multilevel_autocluster(
                    child,
                    false,
                    level,
                    base,
                    max_level,
                    cluster_size_ratio,
                );
                outcome.absorb(child_outcome);
                if outcome.refused.is_some() {
                    return outcome;
                }
            }
        } else {
            // 🔑 The same cluster, one level down. NOT its children.
            let same = self.multilevel_autocluster(
                parent,
                is_root,
                level,
                base,
                max_level,
                cluster_size_ratio,
            );
            outcome.absorb(same);
            if outcome.refused.is_some() {
                return outcome;
            }
        }

        self.update_instances_association(parent);
        outcome
    }

    /// Upstream `breakLargeFlatCluster`, on `siblings[index]`; the new half is appended to
    /// `siblings`, as upstream adds it to the parent's parent.
    ///
    /// 🔑 **Binary naming**: the cluster keeps its id and becomes `<name>_0`; the other half takes
    /// the next id as `<name>_1`. Each half still large and flat is split again at once — the
    /// `_0` half first — so the ids follow that depth-first order.
    ///
    /// 🔑 **The balance is relaxed while every instance lands in ONE block**: 1, then +10 per
    /// retry; MPL-45 when it reaches 90. The seed is 0 on every call.
    fn break_large_flat_cluster(
        &mut self,
        siblings: &mut Vec<Cluster>,
        index: usize,
        max_std_cell: i32,
        max_macro: i32,
    ) -> Result<(), FlatRefusal> {
        use crate::flatpart::*;
        self.update_instances_association(&siblings[index]);
        let flat = self.flat.as_mut().expect("only called with a partitioner context");
        let g = build_flat_hypergraph(
            &siblings[index],
            &FlatInputs {
                design: self.design,
                nets: flat.nets,
                live: &self.live,
                inst_to_cluster: &self.inst_to_cluster,
                bterm_to_cluster: &flat.bterm_to_cluster,
                large_net_threshold: flat.large_net_threshold,
                dbu_per_micron: flat.dbu_per_micron,
            },
        )
        .map_err(FlatRefusal::Error)?;

        let mut call = PartitionCall {
            num_parts: 2,
            balance: DEFAULT_BALANCE_CONSTRAINT,
            seed: 0,
            hyperedge_weights: vec![1.0; g.hyperedges.len()],
            hyperedges: g.hyperedges,
            vertex_weights: g.vertex_weights,
            solution: None,
        };
        let solution = loop {
            if call.balance >= BALANCE_CONSTRAINT_LIMIT {
                return Err(FlatRefusal::Mpl(crate::options::MplError::new(
                    45,
                    "Cannot find a balanced partitioning for the clusters.",
                )));
            }
            let answer = flat.partitioner.partition_k_way_simple(&call);
            let mut recorded = call.clone();
            recorded.solution = answer.as_ref().ok().cloned();
            flat.calls.push(recorded);
            let solution = answer.map_err(|e| FlatRefusal::Unavailable(siblings[index].id, e))?;
            call.balance += BALANCE_CONSTRAINT_RELAXATION_FACTOR;
            if !is_fully_unbalanced(&solution, g.num_other_cluster_vertices) {
                break solution;
            }
        };

        let parent = &mut siblings[index];
        parent.leaf_std_cells.clear();
        parent.leaf_macros.clear();
        let name = std::mem::take(&mut parent.name);
        parent.name = format!("{name}_0");
        let id = self.take_id();
        let mut part_1 = Cluster::new(id, format!("{name}_1"));
        for (k, &inst) in g.insts.iter().enumerate() {
            let target = if solution[g.num_other_cluster_vertices + k] == 0 {
                &mut siblings[index]
            } else {
                &mut part_1
            };
            if self.design.instances[inst].is_block {
                target.leaf_macros.push(inst);
            } else {
                target.leaf_std_cells.push(inst);
            }
        }
        self.update_instances_association(&siblings[index]);
        self.set_cluster_metrics(&mut siblings[index]);
        self.update_instances_association(&part_1);
        self.set_cluster_metrics(&mut part_1);
        siblings.push(part_1);
        let part_1 = siblings.len() - 1;

        if crate::cluster::is_large_flat_cluster(&siblings[index], max_std_cell, max_macro) {
            self.break_large_flat_cluster(siblings, index, max_std_cell, max_macro)?;
        }
        if crate::cluster::is_large_flat_cluster(&siblings[part_1], max_std_cell, max_macro) {
            self.break_large_flat_cluster(siblings, part_1, max_std_cell, max_macro)?;
        }
        Ok(())
    }
}

/// One group of sibling mixed leaves, as `fetchMixedLeaves` collects them.
pub type MixedLeafGroups = Vec<Vec<ClusterId>>;

/// Upstream `fetchMixedLeaves`, with the retyping it performs on the way.
///
/// 🔑 **It MUTATES as it walks**: any child holding no macros is retyped `StdCellCluster` before
/// the leaf test, so the retyping decides which leaves are collected. Reading it as a pure search
/// would gather clusters upstream has already reclassified out of the way.
///
/// ⚠️ **Groups are pushed even when EMPTY**, and one group corresponds to one parent's children —
/// which is what makes the later merge sweep per-parent rather than global.
pub fn fetch_mixed_leaves(parent: &mut Cluster) -> MixedLeafGroups {
    let mut groups = Vec::new();
    let mut sisters = Vec::new();

    for child in &mut parent.children {
        // An IO cluster keeps its own kind whatever its (zero) macro count (OpenROAD #12537;
        // before, it was retyped StdCell here like any child without macros).
        let has_macros = child.num_macro() != 0;
        if !child.is_io_cluster() && !has_macros {
            child.cluster_type = ClusterType::StdCell;
        }
        if child.children.is_empty() {
            if has_macros {
                sisters.push(child.id);
            }
        } else {
            groups.extend(fetch_mixed_leaves(child));
        }
    }

    groups.push(sisters);
    groups
}

/// Every macro a cluster owns: its own leaf macros, plus those inside any module it holds.
///
/// ⚠️ Upstream's `mapMacroInCluster2HardMacro` descends the module tree, so a cluster that holds
/// a module holds that module's macros too — counting only `leaf_macros` misses them entirely.
pub fn macros_of(cluster: &Cluster, design: &crate::design::Design) -> Vec<usize> {
    let mut out = cluster.leaf_macros.clone();
    for &m in &cluster.db_modules {
        hard_macros_of_module(m, design, &mut out);
    }
    out
}

/// Upstream `getHardMacros`: a module's OWN block instances first, in declaration order, then each
/// child module in order — depth first.
///
/// ⚠️ The order is not incidental: `createOneClusterForEachMacro` hands out cluster ids in exactly
/// this sequence, so any other traversal renumbers the whole tree.
fn hard_macros_of_module(
    module: usize,
    design: &crate::design::Design,
    out: &mut Vec<usize>,
) {
    for &i in &design.modules[module].insts {
        let inst = &design.instances[i];
        if crate::design::is_ignored_inst(inst) {
            continue;
        }
        if inst.is_block {
            out.push(i);
        }
    }
    for &c in &design.modules[module].children {
        hard_macros_of_module(c, design, out);
    }
}

/// Apply `breakMixedLeaf` to every mixed leaf under `root`.
///
/// 🔑 **Movable macro clusters go to the mixed leaf's PARENT; fixed ones go to the ROOT.** That is
/// the structural rule, and it is why this cannot be a simple in-place edit of one subtree.
///
/// Returns the virtual connections the split created.
pub fn split_mixed_leaves(
    root: &mut Cluster,
    ctx: &mut SplitCtx,
    next_id: &mut ClusterId,
) -> Vec<(ClusterId, ClusterId)> {
    // The association the descent left behind is the starting point; each split updates it.
    ctx.assoc = associate_instances(root, ctx.design);
    // ⚠️ An IO pad's cluster holds no leaf instances, so the tree walk cannot find it. Upstream
    // writes the pad into the map directly when it creates the cluster; without this the pad's
    // nets would look unconnected and the macros beside them would classify differently.
    for &(inst, id) in &ctx.seed_assoc {
        ctx.assoc[inst] = Some(id);
    }
    let mut to_root: Vec<Cluster> = Vec::new();
    let mut virtual_connections = Vec::new();
    split_recursive(root, true, ctx, next_id, &mut to_root, &mut virtual_connections);
    virtual_connections
}

/// Everything `breakMixedLeaf` needs to rebuild the cluster-level connections after each split.
///
/// ⚠️ Upstream rebuilds them **per mixed leaf** (`clearConnections(); buildNetListConnections()`),
/// not once for the whole pass — the classification of one leaf's macros sees the clusters the
/// previous leaf created. Building them once would classify against a stale netlist.
pub struct SplitCtx<'a> {
    pub design: &'a crate::design::Design,
    /// Each macro's bbox **with its halo**, as `HardMacro` carries it.
    ///
    /// ⛔ Needed only for FIXED macros, and not interchangeable with `design.instances[i].bbox`:
    /// the cluster's own metrics use the UNHALOED area, while the soft macro `setAsFixedMacro`
    /// builds uses the haloed one. Feeding the unhaloed box here shrinks the fixed macro in the
    /// annealer's list and with it the whole packed area.
    pub macro_bboxes: &'a [crate::design::Rect],
    pub nets: &'a [crate::netlist::DbNet],
    pub bterm_to_cluster: Vec<Option<ClusterId>>,
    pub design_has_io_pads: bool,
    pub large_net_threshold: usize,
    /// `(instance, cluster)` pairs no tree walk can recover — today, the IO pads.
    pub seed_assoc: Vec<(usize, ClusterId)>,
    pub assoc: Vec<Option<ClusterId>>,
}

impl SplitCtx<'_> {
    fn connections(&self) -> crate::netlist::Connections {
        let assoc = &self.assoc;
        let bterm = &self.bterm_to_cluster;
        crate::netlist::build_connections(
            self.nets,
            self.design,
            &|i| assoc.get(i).copied().flatten(),
            &|b| bterm.get(b).copied().flatten(),
            self.design_has_io_pads,
            self.large_net_threshold,
        )
    }
}

fn split_recursive(
    parent: &mut Cluster,
    is_root: bool,
    ctx: &mut SplitCtx,
    next_id: &mut ClusterId,
    to_root: &mut Vec<Cluster>,
    virtual_connections: &mut Vec<(ClusterId, ClusterId)>,
) {
    // Post-order, matching `fetchMixedLeaves`: a parent's own leaves are broken only after every
    // deeper parent's have been, so the ids come out in upstream's sequence.
    for child in &mut parent.children {
        if !child.children.is_empty() {
            split_recursive(child, false, ctx, next_id, to_root, virtual_connections);
        }
    }

    let mut new_siblings: Vec<Cluster> = Vec::new();
    let mut new_virtual: Vec<(ClusterId, ClusterId)> = Vec::new();
    for child in &mut parent.children {
        if !child.children.is_empty() || child.cluster_type == ClusterType::StdCell {
            continue;
        }
        let macro_insts = macros_of(child, ctx.design);
        if macro_insts.is_empty() {
            continue;
        }

        // `createOneClusterForEachMacro`: one cluster per macro, named after the instance, ids
        // handed out in `mapMacroInCluster2HardMacro` order.
        let mut macro_clusters = Vec::new();
        let mut descriptors = Vec::new();
        for &i in &macro_insts {
            let inst = &ctx.design.instances[i];
            let mut c = Cluster::new(*next_id, inst.name.clone());
            c.leaf_macros.push(i);
            c.cluster_type = ClusterType::HardMacro;
            c.metrics = crate::cluster::Metrics {
                num_std_cell: 0,
                num_macro: 1,
                std_cell_area: 0,
                macro_area: inst.bbox.area(),
            };
            // Upstream `createOneClusterForEachMacro`: a FIXED macro gets its soft macro here,
            // at clustering time and WITHOUT an outline — absolute and unclipped. `placeChildren`
            // then skips the assignment because the cluster already has one, and clips a separate
            // copy into the annealer's list. See the handoff's "two soft macros".
            if inst.is_fixed {
                let b = ctx.macro_bboxes.get(i).copied().unwrap_or(inst.bbox);
                c.set_as_fixed_macro((
                    b.x_min as i32,
                    b.y_min as i32,
                    b.x_max as i32,
                    b.y_max as i32,
                ));
            }
            c.is_fixed_macro = inst.is_fixed;
            descriptors.push(crate::macroclass::MacroCluster {
                id: *next_id,
                name: inst.name.clone(),
                inst: i,
                is_fixed: inst.is_fixed,
                master: inst.master_id,
            });
            macro_clusters.push(c);
            *next_id += 1;
        }

        // `incorporateNewCluster` associates each macro with its own new cluster BEFORE the
        // netlist connections are rebuilt — that is what makes the signature classification see
        // per-macro clusters rather than the mixed leaf.
        for d in &descriptors {
            ctx.assoc[d.inst] = Some(d.id);
        }
        let conns = ctx.connections();
        let plan = crate::macroclass::break_mixed_leaf(child.id, &descriptors, &conns);
        virtual_connections.extend(plan.virtual_connections.iter().copied());
        // ⚠️ `parent` HERE is upstream's `mixed_leaf->getParent()` — the leaf being broken is
        // `child`. Storing them on `child` would put them under the std-cell cluster, where
        // `buildBundledNets` never looks.
        new_virtual.extend(plan.virtual_connections.iter().copied());

        // `replaceByStdCellCluster`: the leaf keeps its standard cells and becomes one.
        child.leaf_macros.clear();
        child.cluster_type = ClusterType::StdCell;
        child.metrics.num_macro = 0;
        child.metrics.macro_area = 0;

        // ⚠️ Only the leaders survive. `attemptMerge` DESTROYS the cluster it absorbed, so a
        // merged macro cluster is not in the tree at all — keeping it would print an extra line.
        let survivors: Vec<ClusterId> = plan
            .arrays
            .iter()
            .map(|a| a.id)
            .chain(plan.fixed_clusters.iter().copied())
            .collect();
        // A merged macro follows its leader: `attemptMerge` moved its instance there.
        for a in &plan.arrays {
            for &m in &a.members {
                if let Some(d) = descriptors.iter().find(|d| d.id == m) {
                    ctx.assoc[d.inst] = Some(a.id);
                }
            }
        }
        for mut c in macro_clusters {
            if !survivors.contains(&c.id) {
                continue;
            }
            // Upstream `setAsMacroArray`, on every MOVABLE macro cluster — the fixed ones are
            // lifted to the root and never marked.
            c.is_macro_array = plan.arrays.iter().any(|a| a.id == c.id);
            // ⚠️ `attemptMerge` moves the absorbed cluster's macros into the leader, and
            // `setClusterMetrics` then recounts. A leader that kept only its own macro would
            // print `Macros: 1` for a group of four.
            if let Some(a) = plan.arrays.iter().find(|a| a.id == c.id) {
                c.leaf_macros.clear();
                c.metrics = crate::cluster::Metrics::default();
                // 🔑 `Cluster::attemptMerge` does `name_ += "||" + incomer->name_`, so the
                // leader's printed name carries every macro it absorbed, in merge order.
                c.name = a
                    .members
                    .iter()
                    .filter_map(|m| descriptors.iter().find(|d| d.id == *m))
                    .map(|d| d.name.clone())
                    .collect::<Vec<_>>()
                    .join("||");
                for &m in &a.members {
                    let Some(d) = descriptors.iter().find(|d| d.id == m) else { continue };
                    c.leaf_macros.push(d.inst);
                    c.metrics.num_macro += 1;
                    c.metrics.macro_area += ctx.design.instances[d.inst].bbox.area();
                }
            }
            if c.is_fixed_macro && !is_root {
                to_root.push(c);
            } else {
                new_siblings.push(c);
            }
        }
    }

    // At the root, the fixed macros collected from deeper levels were incorporated before the
    // root's own leaves were broken — so they go in first.
    if is_root {
        parent.children.append(to_root);
    }
    parent.children.extend(new_siblings);
    parent.virtual_connections.extend(new_virtual);
}

/// Upstream `updateInstancesAssociation`, applied to a whole tree.
///
/// 🔑 The type decides what a cluster claims, and the two halves are independent:
/// a **HardMacro or Mixed** cluster claims its leaf macros; a **StdCell or Mixed** cluster claims
/// its leaf standard cells. Its modules are walked only for StdCell (macros excluded) and Mixed
/// (macros included) — ℹ️ *macro clusters have no module*.
pub fn associate_instances(root: &Cluster, design: &crate::design::Design) -> Vec<Option<ClusterId>> {
    let mut assoc = vec![None; design.instances.len()];
    associate_cluster(root, design, &mut assoc);
    assoc
}

fn associate_cluster(
    cluster: &Cluster,
    design: &crate::design::Design,
    assoc: &mut [Option<ClusterId>],
) {
    associate_one(cluster, design, assoc);
    for child in &cluster.children {
        associate_cluster(child, design, assoc);
    }
}

/// One cluster's claims, without its children — upstream `updateInstancesAssociation(cluster)`.
///
/// 🔑 **Not recursive over children.** Called on a NON-leaf cluster it still claims everything
/// beneath it, through its own leaf lists and modules, which is how `placeChildren` maps each
/// child's whole subtree onto that child before it rebuilds the connections.
pub fn associate_one(cluster: &Cluster, design: &crate::design::Design, assoc: &mut [Option<ClusterId>]) {
    let t = cluster.cluster_type;
    if t == ClusterType::HardMacro || t == ClusterType::Mixed {
        for &i in &cluster.leaf_macros {
            if !crate::design::is_ignored_inst(&design.instances[i]) {
                assoc[i] = Some(cluster.id);
            }
        }
    }
    if t == ClusterType::StdCell || t == ClusterType::Mixed {
        for &i in &cluster.leaf_std_cells {
            if !crate::design::is_ignored_inst(&design.instances[i]) {
                assoc[i] = Some(cluster.id);
            }
        }
    }
    if t == ClusterType::StdCell || t == ClusterType::Mixed {
        let include_macro = t == ClusterType::Mixed;
        for &m in &cluster.db_modules {
            associate_module(m, cluster.id, include_macro, design, assoc);
        }
    }
}

fn associate_module(
    module: usize,
    id: ClusterId,
    include_macro: bool,
    design: &crate::design::Design,
    assoc: &mut [Option<ClusterId>],
) {
    for &i in &design.modules[module].insts {
        let inst = &design.instances[i];
        if crate::design::is_ignored_inst(inst) {
            continue;
        }
        // ⚠️ `include_macro` false SKIPS block instances — it does not merely avoid overwriting
        // them. A std-cell cluster never claims a macro, even one sitting in its module.
        if !include_macro && inst.is_block {
            continue;
        }
        assoc[i] = Some(id);
    }
    for &c in &design.modules[module].children {
        associate_module(c, id, include_macro, design, assoc);
    }
}

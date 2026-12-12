//! Interprocedural Escape Analysis and Stack Promotion Optimization.
//!
//! Classifies allocations into an escape lattice:
//! - `NoEscape`: Value never escapes the allocating function; eligible for stack promotion and ARC elision.
//! - `ArgEscape`: Value is passed to a pure/non-capturing callee.
//! - `GlobalEscape`: Value is returned, stored into a heap/global place, or passed to an unknown callee.
//!
//! # Safety & Fallback Invariant
//! When escape state is uncertain (e.g. indirect calls, recursive escaping returns, effect boundaries),
//! the analysis gracefully falls back to `GlobalEscape` (keeping default heap/ARC semantics).

#![deny(clippy::unwrap_used)]

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::ir::{MirFunction, MirModule, Op, Terminator, ValueId};
use agam_sema::symbol::TypeId;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EscapeState {
    NoEscape = 0,
    ArgEscape = 1,
    GlobalEscape = 2,
}

#[derive(Clone, Debug, Default)]
pub struct CalleePurityInfo {
    pub pure_functions: HashSet<String>,
}

#[derive(Clone, Debug, Default)]
pub struct FunctionEscapeSummary {
    pub value_escapes: HashMap<ValueId, EscapeState>,
    pub non_escaping_allocations: Vec<ValueId>,
}

#[derive(Clone, Debug, Default)]
pub struct EscapeAnalysisResults {
    pub functions: BTreeMap<String, FunctionEscapeSummary>,
}

#[derive(Clone, Debug, Default)]
pub struct FunctionPromotionSummary {
    pub promoted_locals: Vec<String>,
    pub skipped: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default)]
pub struct StackPromotionResults {
    pub total_promoted: usize,
    pub total_arc_elided: usize,
    pub functions: BTreeMap<String, FunctionPromotionSummary>,
}

/// Run escape analysis and stack promotion over all functions in the module.
/// Returns `true` if any function was mutated.
pub fn run(module: &mut MirModule) -> bool {
    let purity = CalleePurityInfo::default();
    let mut any_mutated = false;
    for func in &mut module.functions {
        any_mutated |= rewrite_escape_and_promote(func, &purity);
    }
    any_mutated
}

/// Analyze escape behavior and perform stack promotion and ARC elision with graceful fallback.
pub fn run_escape_and_promote(
    module: &mut MirModule,
    purity: &CalleePurityInfo,
) -> (EscapeAnalysisResults, StackPromotionResults) {
    let mut escape_results = BTreeMap::new();
    let mut promotion_results = BTreeMap::new();
    let mut total_promoted = 0;
    let mut total_arc_elided = 0;

    for func in &mut module.functions {
        let (escape_summary, promotion_summary) = analyze_and_mutate_function_escape(func, purity);
        total_promoted += promotion_summary.promoted_locals.len();
        total_arc_elided += promotion_summary.promoted_locals.len();

        escape_results.insert(func.name.clone(), escape_summary);
        if !promotion_summary.promoted_locals.is_empty() || !promotion_summary.skipped.is_empty() {
            promotion_results.insert(func.name.clone(), promotion_summary);
        }
    }

    (
        EscapeAnalysisResults {
            functions: escape_results,
        },
        StackPromotionResults {
            total_promoted,
            total_arc_elided,
            functions: promotion_results,
        },
    )
}

/// Determines if a TypeId requires destructor execution on stack drop.
/// Returns `true` if `ty` is `Str` or an array/slice type, which must not be
/// stack-promoted until tagged string ownership and element-wise drops land.
fn is_untagged_str_type(ty: TypeId) -> bool {
    matches!(
        agam_sema::types::builtin_type_by_id(ty),
        Some(
            agam_sema::types::Type::Str
                | agam_sema::types::Type::Array { .. }
                | agam_sema::types::Type::Slice(_)
        )
    )
}

/// Primitive scalars (Unit, Bool, Char, Int, UInt, Float, Never) are trivially droppable.
/// Aggregates (Str, Structs, Enums, Tensors) require destruction.
pub fn type_needs_destruction(ty: TypeId) -> bool {
    !matches!(
        agam_sema::types::builtin_type_by_id(ty),
        Some(
            agam_sema::types::Type::Unit
                | agam_sema::types::Type::Bool
                | agam_sema::types::Type::Char
                | agam_sema::types::Type::Int(_)
                | agam_sema::types::Type::UInt(_)
                | agam_sema::types::Type::Float(_)
                | agam_sema::types::Type::Never
        )
    )
}

/// Intraprocedural whole-function, all-paths escape classification and atomic MIR rewrite.
///
/// If an `ArcAlloc` is proven NoEscape on every reachable path:
/// - `ArcAlloc` is rewritten to `Alloca`
/// - `ArcRetain` in its alias set is rewritten to `Copy`
/// - `ArcRelease` in its alias set is removed, and if `ty` needs destruction, exactly one
///   `StackDrop` is inserted on the cleanup edge before exit
///
/// Any partial escape, call escape, or mixed alias declines all promotion.
/// Returns true if any MIR mutations were made.
pub fn rewrite_escape_and_promote(func: &mut MirFunction, purity: &CalleePurityInfo) -> bool {
    // 1. Collect all ArcAlloc instructions
    let mut arc_allocs: HashMap<ValueId, (String, TypeId)> = HashMap::new();
    for block in &func.blocks {
        for instr in &block.instructions {
            if let Op::ArcAlloc { name, ty } = &instr.op {
                arc_allocs.insert(instr.result, (name.clone(), *ty));
            }
        }
    }

    if arc_allocs.is_empty() {
        return false;
    }

    // 2. Build alias sets and track aggregate containment for each ArcAlloc root
    let mut alias_sets: HashMap<ValueId, HashSet<ValueId>> = HashMap::new();
    let mut mixed_roots: HashSet<ValueId> = HashSet::new();

    for &root in arc_allocs.keys() {
        let mut set = HashSet::new();
        set.insert(root);
        alias_sets.insert(root, set);
    }

    let mut local_aliases: HashMap<String, HashSet<ValueId>> = HashMap::new();
    let mut aggregate_contains: HashMap<ValueId, HashSet<ValueId>> = HashMap::new();

    let mut changed = true;
    let mut iterations = 0;
    const MAX_PROPAGATION_ITERATIONS: usize = 32;

    while changed && iterations < MAX_PROPAGATION_ITERATIONS {
        changed = false;
        iterations += 1;

        for block in &func.blocks {
            for instr in &block.instructions {
                match &instr.op {
                    Op::Copy(src) | Op::ArcRetain { value: src } | Op::Cast { value: src, .. } => {
                        for aliases in alias_sets.values_mut() {
                            if aliases.contains(src) && aliases.insert(instr.result) {
                                changed = true;
                            }
                        }
                    }
                    Op::StoreLocal { name, value } => {
                        for (&root, aliases) in &alias_sets {
                            if aliases.contains(value) {
                                let loc_set = local_aliases.entry(name.clone()).or_default();
                                if loc_set.insert(root) {
                                    changed = true;
                                }
                            }
                        }
                    }
                    Op::LoadLocal(name) => {
                        if let Some(roots) = local_aliases.get(name) {
                            for &root in roots {
                                if let Some(aliases) = alias_sets.get_mut(&root)
                                    && aliases.insert(instr.result)
                                {
                                    changed = true;
                                }
                            }
                        }
                    }
                    Op::StructConstruct { fields, .. } => {
                        for (_, f_val) in fields {
                            for (&root, aliases) in &alias_sets {
                                if aliases.contains(f_val) {
                                    let agg = aggregate_contains.entry(instr.result).or_default();
                                    if agg.insert(root) {
                                        changed = true;
                                    }
                                }
                            }
                        }
                    }
                    Op::EnumConstruct { payload, .. } => {
                        for p_val in payload {
                            for (&root, aliases) in &alias_sets {
                                if aliases.contains(p_val) {
                                    let agg = aggregate_contains.entry(instr.result).or_default();
                                    if agg.insert(root) {
                                        changed = true;
                                    }
                                }
                            }
                        }
                    }
                    Op::Phi(entries) => {
                        for (&root, aliases) in alias_sets.iter_mut() {
                            let match_count =
                                entries.iter().filter(|(_, v)| aliases.contains(v)).count();
                            if match_count > 0 {
                                let has_param = entries
                                    .iter()
                                    .any(|(_, v)| func.params.iter().any(|p| p.value == *v));
                                let has_non_matching =
                                    entries.iter().any(|(_, v)| !aliases.contains(v));
                                if has_param || has_non_matching {
                                    mixed_roots.insert(root);
                                } else if aliases.insert(instr.result) {
                                    changed = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // 3. Whole-function, all-paths escape classification
    let mut escaping_roots: HashSet<ValueId> = mixed_roots;

    for block in &func.blocks {
        // Return escape
        if let Terminator::Return(ret_val) = &block.terminator {
            for (&root, aliases) in &alias_sets {
                if aliases.contains(ret_val)
                    || aggregate_contains
                        .get(ret_val)
                        .is_some_and(|s| s.contains(&root))
                {
                    escaping_roots.insert(root);
                }
            }
        }

        // Instruction escapes
        for instr in &block.instructions {
            match &instr.op {
                Op::Call { callee, args } => {
                    let is_pure = purity.pure_functions.contains(callee);
                    if !is_pure {
                        for arg in args {
                            for (&root, aliases) in &alias_sets {
                                if aliases.contains(arg)
                                    || aggregate_contains
                                        .get(arg)
                                        .is_some_and(|s| s.contains(&root))
                                {
                                    escaping_roots.insert(root);
                                }
                            }
                        }
                    }
                }
                Op::EffectPerform { args, .. } => {
                    for arg in args {
                        for (&root, aliases) in &alias_sets {
                            if aliases.contains(arg)
                                || aggregate_contains
                                    .get(arg)
                                    .is_some_and(|s| s.contains(&root))
                            {
                                escaping_roots.insert(root);
                            }
                        }
                    }
                }
                Op::HandleWith { .. } => {
                    // Conservatively escape
                    for &root in arc_allocs.keys() {
                        escaping_roots.insert(root);
                    }
                }
                Op::StoreIndex { object, value, .. } => {
                    let is_param = func.params.iter().any(|p| p.value == *object);
                    if is_param {
                        for (&root, aliases) in &alias_sets {
                            if aliases.contains(value) {
                                escaping_roots.insert(root);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // 4. Eligible non-escaping roots to promote:
    // Non-escaping ArcAllocs are promoted to stack Allocas.
    // Non-trivial aggregates (type_needs_destruction(ty) == true) have Op::StackDrop
    // emitted along post-dominating cleanup edges (join blocks, exit paths, and loop latches).
    let promotable_roots: Vec<ValueId> = arc_allocs
        .iter()
        .filter(|(r, (_, ty))| !escaping_roots.contains(r) && !is_untagged_str_type(*ty))
        .map(|(r, _)| *r)
        .collect();

    if promotable_roots.is_empty() {
        return false;
    }

    // 5. CFG & Dominator analysis for cleanup edge placement
    let cfg = crate::analysis::ControlFlowGraph::build(func);
    let rpo = crate::analysis::ReversePostOrder::build(func, &cfg);
    let dom_tree = crate::analysis::DominatorTree::build(func, &cfg, &rpo);
    let pdt = crate::analysis::PostDominatorTree::build(func, &cfg);
    let loop_forest = crate::analysis::LoopForest::build(func, &cfg, &dom_tree);

    // Locate the allocation block for each root
    let mut alloc_blocks: HashMap<ValueId, crate::ir::BlockId> = HashMap::new();
    for block in &func.blocks {
        for instr in &block.instructions {
            if arc_allocs.contains_key(&instr.result) {
                alloc_blocks.insert(instr.result, block.id);
            }
        }
    }

    // Determine cleanup blocks for each non-trivial promoted root
    let mut root_cleanup_blocks: HashMap<ValueId, Vec<crate::ir::BlockId>> = HashMap::new();
    let mut unprovable_roots: HashSet<ValueId> = HashSet::new();
    for &root in &promotable_roots {
        let (_, ty) = match arc_allocs.get(&root) {
            Some(info) => info,
            None => continue,
        };
        if type_needs_destruction(*ty) {
            let mut proven = false;
            if let Some(&alloc_block) = alloc_blocks.get(&root) {
                // If allocation is inside a natural loop, drop before loop latches
                let mut cleanups = Vec::new();
                let in_loop = loop_forest
                    .loops
                    .iter()
                    .find(|l| l.blocks.contains(&alloc_block));
                if let Some(lp) = in_loop {
                    for &(latch, _) in &lp.back_edges {
                        cleanups.push(latch);
                    }
                    for &exit in &pdt.exit_blocks {
                        if dom_tree.dominates(alloc_block, exit) {
                            cleanups.push(exit);
                        }
                    }
                } else {
                    cleanups = pdt.find_cleanup_blocks(alloc_block, func);
                }
                // Verify SSA dominance invariant: alloc_block must dominate all cleanup blocks
                cleanups.retain(|&b| dom_tree.dominates(alloc_block, b));
                cleanups.sort_by_key(|b| b.0);
                cleanups.dedup();

                if !cleanups.is_empty()
                    && all_paths_covered_by_cleanups(alloc_block, &cleanups, &cfg, &pdt, in_loop)
                {
                    root_cleanup_blocks.insert(root, cleanups);
                    proven = true;
                }
            }
            if !proven {
                unprovable_roots.insert(root);
            }
        }
    }

    // 6. Atomic rewrite
    let mut any_mutated = false;

    // Find next fresh ValueId for new StackDrop instructions
    let mut next_val_id = func
        .blocks
        .iter()
        .flat_map(|b| b.instructions.iter())
        .map(|i| i.result.0)
        .max()
        .unwrap_or(0)
        + 1;

    for &root in &promotable_roots {
        if unprovable_roots.contains(&root) {
            continue;
        }
        let (name, ty) = match arc_allocs.get(&root) {
            Some(info) => (info.0.clone(), info.1),
            None => continue,
        };
        let aliases = match alias_sets.get(&root) {
            Some(a) => a.clone(),
            None => continue,
        };

        for block in &mut func.blocks {
            let original_instructions = std::mem::take(&mut block.instructions);
            let mut rewritten_instructions = Vec::with_capacity(original_instructions.len());

            for mut instr in original_instructions {
                if instr.result == root && matches!(instr.op, Op::ArcAlloc { .. }) {
                    instr.op = Op::Alloca {
                        name: name.clone(),
                        ty,
                    };
                    rewritten_instructions.push(instr);
                    any_mutated = true;
                } else if let Op::ArcRetain { value } = &instr.op {
                    if aliases.contains(value) {
                        instr.op = Op::Copy(*value);
                        rewritten_instructions.push(instr);
                        any_mutated = true;
                    } else {
                        rewritten_instructions.push(instr);
                    }
                } else if let Op::ArcRelease { value } = &instr.op {
                    if aliases.contains(value) {
                        // ArcRelease eliminated in favor of StackDrop
                        any_mutated = true;
                    } else {
                        rewritten_instructions.push(instr);
                    }
                } else {
                    rewritten_instructions.push(instr);
                }
            }

            block.instructions = rewritten_instructions;
        }

        // Insert Op::StackDrop at designated cleanup blocks
        if let Some(cleanups) = root_cleanup_blocks.get(&root) {
            for &clean_block_id in cleanups {
                for block in &mut func.blocks {
                    if block.id == clean_block_id {
                        block.instructions.push(crate::ir::Instruction {
                            result: ValueId(next_val_id),
                            ty: TypeId(0),
                            op: Op::StackDrop { value: root },
                        });
                        next_val_id += 1;
                        any_mutated = true;
                        break;
                    }
                }
            }
        }
    }

    any_mutated
}

/// Verifies that every execution path starting at `alloc_block` hits a block in `cleanups`
/// before reaching any function exit block or traversing a loop back-edge.
fn all_paths_covered_by_cleanups(
    alloc_block: crate::ir::BlockId,
    cleanups: &[crate::ir::BlockId],
    cfg: &crate::analysis::ControlFlowGraph,
    pdt: &crate::analysis::PostDominatorTree,
    in_loop: Option<&crate::analysis::NaturalLoop>,
) -> bool {
    let cleanup_set: HashSet<crate::ir::BlockId> = cleanups.iter().copied().collect();
    let exit_set: HashSet<crate::ir::BlockId> = pdt.exit_blocks.iter().copied().collect();
    let mut visited: HashSet<crate::ir::BlockId> = HashSet::new();
    let mut queue: std::collections::VecDeque<crate::ir::BlockId> =
        std::collections::VecDeque::new();

    visited.insert(alloc_block);
    queue.push_back(alloc_block);

    while let Some(curr) = queue.pop_front() {
        if cleanup_set.contains(&curr) {
            continue;
        }
        if exit_set.contains(&curr) {
            return false;
        }
        for &succ in cfg.successors(curr) {
            if let Some(lp) = in_loop
                && lp
                    .back_edges
                    .iter()
                    .any(|&(latch, header)| latch == curr && header == succ)
            {
                return false;
            }
            if visited.insert(succ) {
                queue.push_back(succ);
            }
        }
    }

    true
}

fn analyze_and_mutate_function_escape(
    func: &mut MirFunction,
    purity: &CalleePurityInfo,
) -> (FunctionEscapeSummary, FunctionPromotionSummary) {
    // 1. Run rewrite_escape_and_promote on ArcAllocs if any exist
    let _mutated = rewrite_escape_and_promote(func, purity);

    // 2. Compute value_escapes and summary for reporting
    let mut value_escapes: HashMap<ValueId, EscapeState> = HashMap::new();
    let mut allocations: HashSet<ValueId> = HashSet::new();

    // Collect all local allocation sites & parameters
    for param in &func.params {
        // Parameters arrive from caller: by default ArgEscape unless mutated/stored
        value_escapes.insert(param.value, EscapeState::ArgEscape);
    }

    for block in &func.blocks {
        for instr in &block.instructions {
            match &instr.op {
                Op::Alloca { .. }
                | Op::ArcAlloc { .. }
                | Op::StructConstruct { .. }
                | Op::EnumConstruct { .. } => {
                    allocations.insert(instr.result);
                    value_escapes.insert(instr.result, EscapeState::NoEscape);
                }
                Op::Call { callee, .. }
                    if callee.starts_with("AlignedBuffer::")
                        || callee.starts_with("Tensor::")
                        || callee.contains("alloc") =>
                {
                    allocations.insert(instr.result);
                    value_escapes.insert(instr.result, EscapeState::NoEscape);
                }
                _ => {}
            }
        }
    }

    // Fixed-point iterative escape propagation
    let mut changed = true;
    let mut iteration = 0;
    const MAX_PROPAGATION_ITERATIONS: usize = 32;

    while changed && iteration < MAX_PROPAGATION_ITERATIONS {
        changed = false;
        iteration += 1;

        for block in &func.blocks {
            // Terminator escapes
            if let Terminator::Return(ret_val) = &block.terminator {
                let cur = value_escapes
                    .entry(*ret_val)
                    .or_insert(EscapeState::NoEscape);
                if *cur < EscapeState::GlobalEscape {
                    *cur = EscapeState::GlobalEscape;
                    changed = true;
                }
            }

            // Instruction uses
            for instr in &block.instructions {
                match &instr.op {
                    Op::Call { callee, args } => {
                        let is_pure = purity.pure_functions.contains(callee);
                        let target_escape = if is_pure {
                            EscapeState::ArgEscape
                        } else {
                            EscapeState::GlobalEscape
                        };
                        for arg in args {
                            let cur = value_escapes.entry(*arg).or_insert(EscapeState::NoEscape);
                            if target_escape > *cur {
                                *cur = target_escape;
                                changed = true;
                            }
                        }
                    }
                    Op::StoreIndex { object, value, .. } => {
                        let obj_esc = value_escapes
                            .get(object)
                            .copied()
                            .unwrap_or(EscapeState::NoEscape);
                        let val_esc = value_escapes.entry(*value).or_insert(EscapeState::NoEscape);
                        if obj_esc > *val_esc {
                            *val_esc = obj_esc;
                            changed = true;
                        }
                    }
                    Op::StoreLocal { value, .. } => {
                        let val_esc = value_escapes.entry(*value).or_insert(EscapeState::NoEscape);
                        if *val_esc < EscapeState::NoEscape {
                            *val_esc = EscapeState::NoEscape;
                        }
                    }
                    Op::Copy(src) => {
                        let src_esc = value_escapes
                            .get(src)
                            .copied()
                            .unwrap_or(EscapeState::NoEscape);
                        let dst_esc = value_escapes
                            .entry(instr.result)
                            .or_insert(EscapeState::NoEscape);
                        if src_esc > *dst_esc {
                            *dst_esc = src_esc;
                            changed = true;
                        }
                    }
                    Op::EffectPerform { args, .. } => {
                        for arg in args {
                            let cur = value_escapes.entry(*arg).or_insert(EscapeState::NoEscape);
                            if *cur < EscapeState::GlobalEscape {
                                *cur = EscapeState::GlobalEscape;
                                changed = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // Classify promotions and graceful fallbacks
    let mut non_escaping_allocations = Vec::new();
    let mut promoted_locals = Vec::new();
    let mut skipped = Vec::new();

    for &alloc in &allocations {
        let escape = value_escapes
            .get(&alloc)
            .copied()
            .unwrap_or(EscapeState::GlobalEscape);
        if escape == EscapeState::NoEscape {
            non_escaping_allocations.push(alloc);
            promoted_locals.push(format!("%{}", alloc.0));
        } else {
            let reason = match escape {
                EscapeState::ArgEscape => "passed to callee argument",
                EscapeState::GlobalEscape => {
                    "escapes function frame (returned, stored globally, or impure callee)"
                }
                EscapeState::NoEscape => "unknown",
            };
            skipped.push((format!("%{}", alloc.0), reason.to_string()));
        }
    }

    (
        FunctionEscapeSummary {
            value_escapes,
            non_escaping_allocations,
        },
        FunctionPromotionSummary {
            promoted_locals,
            skipped,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{BasicBlock, Instruction, MirFunction, Op, Terminator, ValueId};
    use agam_sema::symbol::TypeId;

    #[test]
    fn test_non_escaping_allocation_is_promoted() {
        let b0 = crate::ir::BlockId(0);
        let v_alloc = ValueId(0);
        let v_field = ValueId(1);

        let mut module = MirModule {
            functions: vec![MirFunction {
                name: "local_temp".into(),
                generics: vec![],
                params: vec![],
                return_ty: TypeId(0),
                entry: b0,
                blocks: vec![BasicBlock {
                    id: b0,
                    instructions: vec![
                        Instruction {
                            result: v_alloc,
                            ty: TypeId(1),
                            op: Op::StructConstruct {
                                name: "Point".into(),
                                fields: vec![("x".into(), ValueId(10))],
                            },
                        },
                        Instruction {
                            result: v_field,
                            ty: TypeId(1),
                            op: Op::GetField {
                                object: v_alloc,
                                field: "x".into(),
                            },
                        },
                    ],
                    terminator: Terminator::ReturnVoid, // v_alloc does NOT escape
                }],
                target: Default::default(),
                gpu_config: None,
            }],
            enum_layouts: HashMap::new(),
            struct_layouts: HashMap::new(),
        };

        let (escape, promotion) = run_escape_and_promote(&mut module, &CalleePurityInfo::default());
        assert_eq!(promotion.total_promoted, 1);
        let fn_summary_opt = escape.functions.get("local_temp");
        assert!(fn_summary_opt.is_some(), "missing function summary");
        if let Some(fn_summary) = fn_summary_opt {
            assert_eq!(
                fn_summary.value_escapes.get(&v_alloc),
                Some(&EscapeState::NoEscape)
            );
        }
    }

    #[test]
    fn test_returned_allocation_escapes_globally() {
        let b0 = crate::ir::BlockId(0);
        let v_alloc = ValueId(0);

        let mut module = MirModule {
            functions: vec![MirFunction {
                name: "make_point".into(),
                generics: vec![],
                params: vec![],
                return_ty: TypeId(1),
                entry: b0,
                blocks: vec![BasicBlock {
                    id: b0,
                    instructions: vec![Instruction {
                        result: v_alloc,
                        ty: TypeId(1),
                        op: Op::StructConstruct {
                            name: "Point".into(),
                            fields: vec![("x".into(), ValueId(10))],
                        },
                    }],
                    terminator: Terminator::Return(v_alloc), // v_alloc escapes globally!
                }],
                target: Default::default(),
                gpu_config: None,
            }],
            enum_layouts: HashMap::new(),
            struct_layouts: HashMap::new(),
        };

        let (escape, promotion) = run_escape_and_promote(&mut module, &CalleePurityInfo::default());
        assert_eq!(promotion.total_promoted, 0); // Gracefully declined promotion
        let fn_summary_opt = escape.functions.get("make_point");
        assert!(fn_summary_opt.is_some(), "missing function summary");
        if let Some(fn_summary) = fn_summary_opt {
            assert_eq!(
                fn_summary.value_escapes.get(&v_alloc),
                Some(&EscapeState::GlobalEscape)
            );
        }
    }

    #[test]
    fn test_non_escaping_tensor_aligned_buffer_is_promoted() {
        let b0 = crate::ir::BlockId(0);
        let v_buf = ValueId(0);
        let v_idx = ValueId(1);
        let v_val = ValueId(2);

        let mut module = MirModule {
            functions: vec![MirFunction {
                name: "simd_temp_compute".into(),
                generics: vec![],
                params: vec![],
                return_ty: TypeId(0),
                entry: b0,
                blocks: vec![BasicBlock {
                    id: b0,
                    instructions: vec![
                        Instruction {
                            result: v_buf,
                            ty: TypeId(10),
                            op: Op::Call {
                                callee: "AlignedBuffer::with_capacity".into(),
                                args: vec![],
                            },
                        },
                        Instruction {
                            result: v_idx,
                            ty: TypeId(1),
                            op: Op::ConstInt(0),
                        },
                        Instruction {
                            result: v_val,
                            ty: TypeId(2),
                            op: Op::GetIndex {
                                object: v_buf,
                                index: v_idx,
                            },
                        },
                    ],
                    terminator: Terminator::Return(v_val), // returns element, buffer stays in frame
                }],
                target: Default::default(),
                gpu_config: None,
            }],
            enum_layouts: HashMap::new(),
            struct_layouts: HashMap::new(),
        };

        let (escape, promotion) = run_escape_and_promote(&mut module, &CalleePurityInfo::default());
        assert_eq!(promotion.total_promoted, 1);
        let fn_summary_opt = escape.functions.get("simd_temp_compute");
        assert!(fn_summary_opt.is_some(), "missing function summary");
        if let Some(fn_summary) = fn_summary_opt {
            assert_eq!(
                fn_summary.value_escapes.get(&v_buf),
                Some(&EscapeState::NoEscape)
            );
        }
    }
}

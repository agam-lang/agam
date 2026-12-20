//! Cranelift-backed JIT execution for the current Phase 14 scalar MIR subset.
#![allow(
    clippy::collapsible_if,
    clippy::missing_transmute_annotations,
    clippy::too_many_arguments
)]

pub mod osr;

pub use osr::{DeoptBailout, DeoptReason, JitTier, OsrEngine, OsrFrameState, StackSlotValue};

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{CStr, CString, c_char};
use std::hash::{Hash, Hasher};
use std::mem;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use agam_errors::NyayaProof;
use agam_mir::analysis::{
    CallCacheAnalysis, CallCacheMode as MirCallCacheMode, CallCacheRejectReason, CallCacheRequest,
};
use agam_mir::ir::*;
use agam_profile::{
    CallCacheFunctionProfile, CallCacheSpecializationFeedbackProfile, CallCacheSpecializationHint,
    CallCacheSpecializationPlan, StableScalarValueProfile, specialization_hint,
};
use agam_sema::types::{FloatSize, IntSize, Type, builtin_type_by_id};
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::immediates::{Ieee32, Ieee64};
use cranelift_codegen::ir::{
    AbiParam, InstBuilder, StackSlotData, StackSlotKind, Type as ClifType, UserFuncName, Value,
    types,
};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::Variable;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module, default_libcall_names};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JitType {
    Int { bits: u16, signed: bool },
    Float32,
    Float64,
    Bool,
    Str,
    OpaquePtr,
    Unit,
}

impl JitType {
    fn clif_type(self, pointer_type: ClifType) -> ClifType {
        match self {
            JitType::Int { bits, .. } => match bits {
                0..=8 => types::I8,
                9..=16 => types::I16,
                17..=32 => types::I32,
                33..=64 => types::I64,
                65..=128 => types::I128,
                _ => types::I64,
            },
            JitType::Float32 => types::F32,
            JitType::Float64 => types::F64,
            JitType::Bool | JitType::Unit => types::I8,
            JitType::Str | JitType::OpaquePtr => pointer_type,
        }
    }

    fn is_float(self) -> bool {
        matches!(self, JitType::Float32 | JitType::Float64)
    }

    fn is_pointer_like(self) -> bool {
        matches!(self, JitType::Str | JitType::OpaquePtr)
    }

    fn int_spec(self) -> Option<(u16, bool)> {
        match self {
            JitType::Int { bits, signed } => Some((bits, signed)),
            JitType::Bool | JitType::Unit => Some((8, false)),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
struct BuiltinSig {
    return_ty: JitType,
}

#[derive(Clone)]
struct FunctionLayout {
    params: Vec<JitType>,
    return_ty: JitType,
    value_types: HashMap<ValueId, JitType>,
    local_types: HashMap<String, JitType>,
    value_struct_names: HashMap<ValueId, String>,
    local_struct_names: HashMap<String, String>,
    enum_payload_slots: HashMap<ValueId, Vec<EnumPayloadSlot>>,
    local_enum_payload_slots: HashMap<String, Vec<EnumPayloadSlot>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EnumPayloadSlot {
    offset_bits: u16,
    width_bits: u16,
    ty: JitType,
}

#[derive(Default)]
struct RuntimeArgs {
    storage: Vec<CString>,
    argv: Vec<*const c_char>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JitOptions {
    pub call_cache: bool,
    pub call_cache_only: Vec<String>,
    pub call_cache_exclude: Vec<String>,
    pub call_cache_optimize: bool,
    pub call_cache_optimize_only: Vec<String>,
    pub call_cache_specializations: Vec<CallCacheSpecializationPlan>,
    pub call_cache_capacity: usize,
    pub call_cache_warmup: u64,
}

impl Default for JitOptions {
    fn default() -> Self {
        Self {
            call_cache: false,
            call_cache_only: Vec::new(),
            call_cache_exclude: Vec::new(),
            call_cache_optimize: false,
            call_cache_optimize_only: Vec::new(),
            call_cache_specializations: Vec::new(),
            call_cache_capacity: DEFAULT_CALL_CACHE_CAPACITY,
            call_cache_warmup: DEFAULT_CALL_CACHE_WARMUP,
        }
    }
}

pub static SYSCALL_WARNING_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Query the total number of times `Op::Syscall` fallback warning has been emitted in JIT compilation.
pub fn syscall_warning_count() -> usize {
    SYSCALL_WARNING_COUNT.load(Ordering::Relaxed)
}

/// Constructs the canonical Nyāya 4-part proof for an unsupported `Op::Syscall` in JIT mode.
pub fn jit_syscall_nyaya_proof() -> NyayaProof {
    NyayaProof::new(
        "Op::Syscall instruction encountered during Cranelift JIT compilation",
        "Cranelift JIT engine cannot emit direct inline assembly or pin native syscall machine registers",
        Some(
            "Compile with the LLVM AOT backend (`agamc build --backend llvm` or `agamc run --backend llvm`) for native syscall execution",
        ),
        "Direct kernel transitions (Op::Syscall) require target-specific machine register constraints provided by LLVM AOT",
    )
}

/// Formats the complete Nyāya-structured diagnostic warning string for JIT syscall fallback.
pub fn format_jit_syscall_warning() -> String {
    let proof = jit_syscall_nyaya_proof();
    format!(
        "warning: Op::Syscall is unsupported in Cranelift JIT mode\n\
           = note: direct system calls require the LLVM AOT backend\n\
         --- Nyāya 4-Part Proof (Nyāya-śāstra) ---\n\
           [Fact / Pratijñā]   {}\n\
           [Reason / Hetu]    {}\n\
           [Fix / Udāharaṇa]  {}\n\
           [Law / Nigamana]   {}",
        proof.fact,
        proof.reason,
        proof.fix.as_deref().unwrap_or(""),
        proof.law
    )
}

fn emit_jit_syscall_warning() {
    eprintln!("{}", format_jit_syscall_warning());
    SYSCALL_WARNING_COUNT.fetch_add(1, Ordering::Relaxed);
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum JitValue {
    Unit,
    Bool(bool),
    Int(i128),
    UInt(u128),
    Float32(f32),
    Float64(f64),
    Pointer(usize),
}

pub struct CompiledJitModule {
    jit: AgamJit,
    function_ptrs: HashMap<String, *const u8>,
    options: JitOptions,
}

impl CompiledJitModule {
    pub fn compile(module: &MirModule, options: JitOptions) -> Result<Self, String> {
        let layouts = analyze_module(module);
        let call_cache_analysis = build_call_cache_analysis(module, &layouts, &options);
        let call_cache_plan = call_cache_plan_from_analysis(&call_cache_analysis);
        let specializations =
            build_specialization_registry(module, &layouts, &options.call_cache_specializations);

        let mut flag_builder = settings::builder();
        flag_builder
            .set("opt_level", "speed")
            .map_err(|e| format!("failed to set Cranelift opt level: {e}"))?;
        flag_builder
            .set("use_colocated_libcalls", "false")
            .map_err(|e| format!("failed to configure Cranelift libcalls: {e}"))?;
        flag_builder
            .set("is_pic", "false")
            .map_err(|e| format!("failed to configure Cranelift PIC mode: {e}"))?;
        let isa_builder = cranelift_native::builder()
            .map_err(|e| format!("unsupported host ISA for JIT: {e}"))?;
        let isa = isa_builder
            .finish(settings::Flags::new(flag_builder))
            .map_err(|e| format!("failed to build Cranelift host ISA: {e}"))?;
        let mut builder = JITBuilder::with_isa(isa, default_libcall_names());
        register_runtime_symbols(&mut builder);

        let mut jit = AgamJit {
            module: JITModule::new(builder),
            layouts,
            func_ids: HashMap::new(),
            imported_funcs: HashMap::new(),
            string_data: HashMap::new(),
            next_string_id: 0,
            call_cache_plan,
            specializations,
            struct_layouts: module.struct_layouts.clone(),
        };

        jit.declare_functions(module)?;
        jit.declare_strings(module)?;
        jit.define_functions(module)?;
        jit.module
            .finalize_definitions()
            .map_err(|e| format!("failed to finalize JIT definitions: {e}"))?;

        let function_ptrs = jit
            .func_ids
            .iter()
            .map(|(name, id)| (name.clone(), jit.module.get_finalized_function(*id)))
            .collect();

        Ok(Self {
            jit,
            function_ptrs,
            options,
        })
    }

    pub fn run_function(&self, function_name: &str, args: &[String]) -> Result<JitValue, String> {
        let layout = self
            .jit
            .layouts
            .get(function_name)
            .cloned()
            .ok_or_else(|| format!("missing `{function_name}` function for JIT execution"))?;

        if !layout.params.is_empty() {
            return Err(format!(
                "`agamc test` currently requires `{function_name}` without parameters"
            ));
        }

        let func_ptr = *self
            .function_ptrs
            .get(function_name)
            .ok_or_else(|| format!("missing JIT handle for `{function_name}`"))?;

        with_runtime_args(args, || {
            with_call_cache(
                &self.jit.call_cache_plan,
                &self.jit.specializations,
                &self.options,
                || unsafe { call_zero_arg_function(func_ptr, layout) },
            )
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct JitCallCacheStats {
    pub enabled: bool,
    pub total_calls: u64,
    pub total_hits: u64,
    pub total_stores: u64,
    pub functions: Vec<JitFunctionCallCacheStats>,
}

#[derive(Clone, Debug, Default)]
pub struct JitFunctionCallCacheStats {
    pub name: String,
    pub calls: u64,
    pub hits: u64,
    pub stores: u64,
    pub entries: usize,
    pub profile: CallCacheFunctionProfile,
}

#[derive(Clone, Default)]
struct CallCachePlan {
    function_slots: HashMap<String, i32>,
    function_names: Vec<String>,
    function_modes: Vec<CallCacheMode>,
}

impl CallCachePlan {
    fn slot_for(&self, name: &str) -> Option<i32> {
        self.function_slots.get(name).copied()
    }
}

#[derive(Clone, Debug, Default)]
struct SpecializationRegistry {
    by_function: HashMap<String, Vec<JitFunctionSpecialization>>,
}

#[derive(Clone, Debug)]
struct JitFunctionSpecialization {
    clone_name: String,
    stable_values: Vec<StableScalarValueProfile>,
    feedback_index: usize,
}

impl JitFunctionSpecialization {
    fn stable_bits_for(&self, index: usize) -> Option<u64> {
        self.stable_values
            .iter()
            .find(|value| value.index == index)
            .map(|value| value.raw_bits)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CallCacheMode {
    Basic,
    Optimize,
}

#[derive(Default)]
struct CallCacheThreadState {
    active: Option<CallCacheRuntime>,
    last_run: Option<JitCallCacheStats>,
}

struct CallCacheRuntime {
    warmup: u64,
    capacity: usize,
    optimized_entries: usize,
    tick: u64,
    functions: Vec<CallCacheFunctionState>,
}

struct CallCacheFunctionState {
    name: String,
    mode: CallCacheMode,
    calls: u64,
    hits: u64,
    stores: u64,
    entries: HashMap<CallCacheKey, CallCacheEntry>,
    pending_candidates: [Option<PendingCallCacheCandidate>; MAX_PENDING_CALL_CACHE_CANDIDATES],
    observed_keys: HashMap<CallCacheKey, ObservedCallCacheKey>,
    arg_profiles: Vec<ScalarArgumentProfile>,
    reuse_distance_total: u64,
    reuse_distance_samples: u64,
    max_reuse_distance: u64,
    hottest_key: Option<(CallCacheKey, u64)>,
    specialization_feedback: Vec<SpecializationFeedbackState>,
    specialization_guard_hits: u64,
    specialization_guard_fallbacks: u64,
}

#[derive(Clone, Default)]
struct SpecializationFeedbackState {
    stable_values: Vec<StableScalarValueProfile>,
    hits: u64,
    fallbacks: u64,
}

#[derive(Clone, Copy)]
struct CallCacheEntry {
    value: u64,
    hits: u32,
    last_touch: u64,
    payoff_score: u32,
}

#[derive(Clone, Copy)]
struct PendingCallCacheCandidate {
    key: CallCacheKey,
    hits: u16,
    last_touch: u64,
}

#[derive(Clone, Copy)]
struct ObservedCallCacheKey {
    hits: u64,
    last_seen: u64,
    last_reuse_distance: Option<u64>,
}

#[derive(Default)]
struct ScalarArgumentProfile {
    counts: HashMap<u64, u64>,
}

impl CallCacheFunctionState {
    fn observe_call(&mut self, key: CallCacheKey, tick: u64) {
        for (index, arg) in key.args[..key.len as usize].iter().copied().enumerate() {
            if let Some(profile) = self.arg_profiles.get_mut(index) {
                profile.observe(arg);
            }
        }

        if let Some(observed) = self.observed_keys.get_mut(&key) {
            observed.hits = observed.hits.saturating_add(1);
            let reuse_distance = tick.saturating_sub(observed.last_seen);
            observed.last_reuse_distance = Some(reuse_distance);
            self.reuse_distance_total = self.reuse_distance_total.saturating_add(reuse_distance);
            self.reuse_distance_samples = self.reuse_distance_samples.saturating_add(1);
            self.max_reuse_distance = self.max_reuse_distance.max(reuse_distance);
            observed.last_seen = tick;
            let hits = observed.hits;
            if self
                .hottest_key
                .map(|(_, hottest_hits)| hits > hottest_hits)
                .unwrap_or(true)
            {
                self.hottest_key = Some((key, hits));
            }
            return;
        }

        self.evict_observed_key_if_needed();
        self.observed_keys.insert(
            key,
            ObservedCallCacheKey {
                hits: 1,
                last_seen: tick,
                last_reuse_distance: None,
            },
        );
        if self.hottest_key.is_none() {
            self.hottest_key = Some((key, 1));
        }
    }

    fn evict_observed_key_if_needed(&mut self) {
        if self.observed_keys.len() < MAX_PROFILED_CALL_CACHE_KEYS {
            return;
        }
        let Some(victim_key) = self
            .observed_keys
            .iter()
            .min_by_key(|(_, observed)| (observed.hits, observed.last_seen))
            .map(|(key, _)| *key)
        else {
            return;
        };
        self.observed_keys.remove(&victim_key);
        if self
            .hottest_key
            .map(|(key, _)| key == victim_key)
            .unwrap_or(false)
        {
            self.hottest_key = self
                .observed_keys
                .iter()
                .max_by_key(|(_, observed)| observed.hits)
                .map(|(key, observed)| (*key, observed.hits));
        }
    }

    fn observation_for_key(
        &self,
        key: &CallCacheKey,
        capacity: usize,
    ) -> agam_profile::AdaptiveAdmissionObservation {
        let candidate = self
            .observed_keys
            .get(key)
            .copied()
            .unwrap_or(ObservedCallCacheKey {
                hits: 1,
                last_seen: 0,
                last_reuse_distance: None,
            });
        let stable_argument_slots = self
            .arg_profiles
            .iter()
            .filter(|profile| {
                profile
                    .hottest_value()
                    .map(|(_, hits)| self.calls >= 8 && hits.saturating_mul(4) >= self.calls * 3)
                    .unwrap_or(false)
            })
            .count();

        agam_profile::AdaptiveAdmissionObservation {
            total_calls: self.calls,
            total_hits: self.hits,
            unique_keys: self.observed_keys.len(),
            cached_entries: self.entries.len(),
            capacity,
            candidate_hits: candidate.hits,
            candidate_reuse_distance: candidate.last_reuse_distance,
            hottest_key_hits: self.hottest_key.map(|(_, hits)| hits).unwrap_or(0),
            stable_argument_slots,
            specialization_guard_hits: self.specialization_guard_hits,
            specialization_guard_fallbacks: self.specialization_guard_fallbacks,
            optimize_mode: self.mode == CallCacheMode::Optimize,
        }
    }

    fn specialization_feedback_counts(
        &self,
    ) -> impl Iterator<Item = agam_profile::SpecializationFeedbackCounts> + '_ {
        self.specialization_feedback.iter().map(|feedback| {
            agam_profile::SpecializationFeedbackCounts {
                guard_hits: feedback.hits,
                guard_fallbacks: feedback.fallbacks,
            }
        })
    }

    fn profile_snapshot(&self) -> CallCacheFunctionProfile {
        let avg_reuse_distance = self
            .reuse_distance_total
            .checked_div(self.reuse_distance_samples);
        let stable_values: Vec<StableScalarValueProfile> = self
            .arg_profiles
            .iter()
            .enumerate()
            .filter_map(|(index, profile)| {
                let (raw_bits, hits) = profile.hottest_value()?;
                if self.calls >= 8 && hits.saturating_mul(4) >= self.calls * 3 {
                    Some(StableScalarValueProfile {
                        index,
                        raw_bits,
                        matches: hits,
                    })
                } else {
                    None
                }
            })
            .collect();
        let specialization_profiles = self
            .specialization_feedback
            .iter()
            .filter(|specialization| {
                specialization.hits.saturating_add(specialization.fallbacks) > 0
            })
            .map(|specialization| CallCacheSpecializationFeedbackProfile {
                stable_values: specialization.stable_values.clone(),
                guard_hits: specialization.hits,
                guard_fallbacks: specialization.fallbacks,
            })
            .collect();

        let mut profile = CallCacheFunctionProfile {
            unique_keys: self.observed_keys.len(),
            hottest_key_hits: self.hottest_key.map(|(_, hits)| hits).unwrap_or(0),
            avg_reuse_distance,
            max_reuse_distance: if self.reuse_distance_samples > 0 {
                Some(self.max_reuse_distance)
            } else {
                None
            },
            stable_values,
            specialization_guard_hits: self.specialization_guard_hits,
            specialization_guard_fallbacks: self.specialization_guard_fallbacks,
            specialization_profiles,
            specialization_hint: CallCacheSpecializationHint::None,
        };
        profile.specialization_hint = specialization_hint(self.calls, &profile);
        profile
    }

    fn remove_pending_candidate(&mut self, key: &CallCacheKey) {
        for slot in &mut self.pending_candidates {
            let matches = slot
                .as_ref()
                .map(|candidate| candidate.key == *key)
                .unwrap_or(false);
            if matches {
                *slot = None;
                return;
            }
        }
    }

    fn record_pending_candidate(&mut self, key: CallCacheKey, tick: u64) -> u32 {
        for slot in &mut self.pending_candidates {
            if let Some(candidate) = slot.as_mut() {
                if candidate.key == key {
                    candidate.hits = candidate.hits.saturating_add(1);
                    candidate.last_touch = tick;
                    return candidate.hits as u32;
                }
            }
        }

        if let Some(slot) = self
            .pending_candidates
            .iter_mut()
            .find(|slot| slot.is_none())
        {
            *slot = Some(PendingCallCacheCandidate {
                key,
                hits: 1,
                last_touch: tick,
            });
            return 1;
        }

        let Some(victim_index) = self.pending_candidate_victim_index() else {
            return 1;
        };
        let victim = self.pending_candidates[victim_index]
            .as_mut()
            .expect("pending candidate victim must exist");
        if victim.hits <= OPTIMIZED_CALL_CACHE_MIN_REPEATS {
            *victim = PendingCallCacheCandidate {
                key,
                hits: 1,
                last_touch: tick,
            };
            return 1;
        }

        victim.hits -= 1;
        victim.last_touch = tick;
        1
    }

    fn pending_candidate_victim_index(&self) -> Option<usize> {
        self.pending_candidates
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| {
                slot.map(|candidate| (index, (candidate.hits, candidate.last_touch)))
            })
            .min_by_key(|(_, score)| *score)
            .map(|(index, _)| index)
    }
}

impl ScalarArgumentProfile {
    fn observe(&mut self, value: u64) {
        if let Some(count) = self.counts.get_mut(&value) {
            *count = count.saturating_add(1);
            return;
        }
        if self.counts.len() >= MAX_PROFILED_SCALAR_VALUES {
            let Some(victim) = self
                .counts
                .iter()
                .min_by_key(|(_, hits)| **hits)
                .map(|(value, _)| *value)
            else {
                return;
            };
            self.counts.remove(&victim);
        }
        self.counts.insert(value, 1);
    }

    fn hottest_value(&self) -> Option<(u64, u64)> {
        self.counts
            .iter()
            .max_by_key(|(_, hits)| **hits)
            .map(|(value, hits)| (*value, *hits))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CallCacheKey {
    len: u8,
    args: [u64; MAX_CALL_CACHE_ARGS],
}

thread_local! {
    static JIT_RUNTIME_ARGS: RefCell<RuntimeArgs> = RefCell::new(RuntimeArgs::default());
    static JIT_CALL_CACHE: RefCell<CallCacheThreadState> = RefCell::new(CallCacheThreadState::default());
    static JIT_OUTPUT_CAPTURE: RefCell<Option<String>> = const { RefCell::new(None) };
    static JIT_FREE_CALL_COUNT: RefCell<usize> = const { RefCell::new(0) };
}

#[doc(hidden)]
pub fn test_get_free_call_count() -> usize {
    JIT_FREE_CALL_COUNT.with(|c| *c.borrow())
}

#[doc(hidden)]
pub fn test_reset_free_call_count() {
    JIT_FREE_CALL_COUNT.with(|c| *c.borrow_mut() = 0);
}

static START_TIME: OnceLock<Instant> = OnceLock::new();

const RT_PRINT_I64: &str = "__agam_jit_print_i64";
const RT_PRINT_U64: &str = "__agam_jit_print_u64";
const RT_PRINT_F64: &str = "__agam_jit_print_f64";
const RT_PRINT_STR: &str = "__agam_jit_print_str";
const RT_PRINT_BOOL: &str = "__agam_jit_print_bool";
const RT_PRINT_SPACE: &str = "__agam_jit_print_space";
const RT_PRINT_NEWLINE: &str = "__agam_jit_print_newline";
const RT_ARGC: &str = "__agam_jit_argc";
const RT_ARGV: &str = "__agam_jit_argv";
const RT_PARSE_INT: &str = "__agam_jit_parse_int";
const RT_CLOCK: &str = "__agam_jit_clock";
const RT_MEMO_LOOKUP: &str = "__agam_jit_memo_lookup";
const RT_MEMO_STORE: &str = "__agam_jit_memo_store";
const RT_SPECIALIZATION_HIT: &str = "__agam_jit_specialization_hit";
const RT_SPECIALIZATION_FALLBACK: &str = "__agam_jit_specialization_fallback";
const RT_SPECIALIZATION_ENABLED: &str = "__agam_jit_specialization_enabled";
const RT_FREE: &str = "__agam_jit_free";
const RT_STR_CONCAT: &str = "__agam_jit_str_concat";
const RT_INT_TO_STR: &str = "__agam_jit_int_to_str";
const RT_FLOAT_TO_STR: &str = "__agam_jit_float_to_str";
const RT_BOOL_TO_STR: &str = "__agam_jit_bool_to_str";
const RT_STR_LEN: &str = "__agam_jit_str_len";
const RT_ARRAY_ALLOC: &str = "__agam_jit_array_alloc";
const RT_ARRAY_LEN: &str = "__agam_jit_array_len";
const RT_BOUNDS_PANIC: &str = "__agam_jit_bounds_panic";
const RT_ARRAY_ENSURE_UNIQUE: &str = "__agam_jit_array_ensure_unique";
const RT_ARRAY_RETAIN: &str = "__agam_jit_array_retain";
const RT_ARRAY_GET: &str = "__agam_jit_array_get";
const RT_ARRAY_SET: &str = "__agam_jit_array_set";
const MAX_CALL_CACHE_ARGS: usize = 4;
const DEFAULT_CALL_CACHE_CAPACITY: usize = 256;
const DEFAULT_CALL_CACHE_WARMUP: u64 = 32;
const OPTIMIZED_CALL_CACHE_MIN_REPEATS: u16 = 2;
const MAX_PENDING_CALL_CACHE_CANDIDATES: usize = 8;
const MAX_PROFILED_CALL_CACHE_KEYS: usize = 64;
const MAX_PROFILED_SCALAR_VALUES: usize = 16;
const ENUM_PACK_BITS: u16 = 64;
const ENUM_TAG_BITS: u16 = 32;

pub fn run_main(module: &MirModule, args: &[String]) -> Result<i32, String> {
    run_main_with_options(module, args, JitOptions::default())
}

pub fn run_function(
    module: &MirModule,
    function_name: &str,
    args: &[String],
) -> Result<JitValue, String> {
    run_function_with_options(module, function_name, args, JitOptions::default())
}

pub fn run_function_with_options(
    module: &MirModule,
    function_name: &str,
    args: &[String],
    options: JitOptions,
) -> Result<JitValue, String> {
    CompiledJitModule::compile(module, options)?.run_function(function_name, args)
}

pub fn run_main_with_options(
    module: &MirModule,
    args: &[String],
    options: JitOptions,
) -> Result<i32, String> {
    let value = run_function_with_options(module, "main", args, options)?;
    jit_value_to_exit_code(value)
}

pub fn run_main_with_options_captured(
    module: &MirModule,
    args: &[String],
    options: JitOptions,
) -> Result<(i32, String), String> {
    let (result, stdout) = with_captured_output(|| run_main_with_options(module, args, options));
    result.map(|exit_code| (exit_code, stdout))
}

struct AgamJit {
    module: JITModule,
    layouts: HashMap<String, FunctionLayout>,
    func_ids: HashMap<String, FuncId>,
    imported_funcs: HashMap<String, FuncId>,
    string_data: HashMap<String, DataId>,
    next_string_id: usize,
    call_cache_plan: CallCachePlan,
    specializations: SpecializationRegistry,
    /// Module-level struct layouts for field-name → index resolution in GetField.
    struct_layouts: HashMap<String, StructLayout>,
}

impl AgamJit {
    fn declare_functions(&mut self, module: &MirModule) -> Result<(), String> {
        for func in &module.functions {
            let layout = self
                .layouts
                .get(&func.name)
                .cloned()
                .ok_or_else(|| format!("missing JIT layout for `{}`", func.name))?;
            self.declare_named_function(&func.name, &layout)?;
            if let Some(specializations) = self.specializations.by_function.get(&func.name).cloned()
            {
                for specialization in specializations {
                    self.declare_named_function(&specialization.clone_name, &layout)?;
                }
            }
        }
        Ok(())
    }

    fn declare_named_function(
        &mut self,
        emitted_name: &str,
        layout: &FunctionLayout,
    ) -> Result<(), String> {
        let signature = self.signature_for(layout);
        let func_id = self
            .module
            .declare_function(emitted_name, Linkage::Local, &signature)
            .map_err(|e| format!("failed to declare JIT function `{emitted_name}`: {e}"))?;
        self.func_ids.insert(emitted_name.to_string(), func_id);
        Ok(())
    }

    fn declare_strings(&mut self, module: &MirModule) -> Result<(), String> {
        for func in &module.functions {
            for block in &func.blocks {
                for instr in &block.instructions {
                    if let Op::ConstString(value) = &instr.op {
                        let _ = self.string_data_id(value)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn define_functions(&mut self, module: &MirModule) -> Result<(), String> {
        for func in &module.functions {
            self.define_function(func, &func.name, None)?;
            if let Some(specializations) = self.specializations.by_function.get(&func.name).cloned()
            {
                for specialization in specializations {
                    self.define_function(func, &specialization.clone_name, Some(&specialization))?;
                }
            }
        }
        Ok(())
    }

    fn define_function(
        &mut self,
        func: &MirFunction,
        emitted_name: &str,
        specialization: Option<&JitFunctionSpecialization>,
    ) -> Result<(), String> {
        let layout = self
            .layouts
            .get(&func.name)
            .cloned()
            .ok_or_else(|| format!("missing JIT layout for `{}`", func.name))?;
        let func_id = *self
            .func_ids
            .get(emitted_name)
            .ok_or_else(|| format!("missing JIT id for `{emitted_name}`"))?;

        let mut ctx = self.module.make_context();
        ctx.func.signature = self.signature_for(&layout);
        ctx.func.name = UserFuncName::user(0, func_id.as_u32());

        let mut func_ctx = FunctionBuilderContext::new();
        {
            let mut builder = FunctionBuilder::new(&mut ctx.func, &mut func_ctx);
            let pointer_type = self.module.target_config().pointer_type();
            let mem_flags = cranelift_codegen::ir::MemFlags::new();

            let mut blocks = HashMap::new();
            for block in &func.blocks {
                blocks.insert(block.id, builder.create_block());
            }
            let predecessor_totals = predecessor_counts(func);
            let mut seen_predecessors: HashMap<BlockId, usize> = HashMap::new();

            let entry_block = *blocks
                .get(&func.entry)
                .ok_or_else(|| format!("missing entry block for `{}`", func.name))?;
            builder.switch_to_block(entry_block);
            builder.append_block_params_for_function_params(entry_block);
            builder.seal_block(entry_block);

            let param_block_values = builder.block_params(entry_block).to_vec();
            let mut local_vars = HashMap::new();
            for (name, ty) in &layout.local_types {
                let var = builder.declare_var(ty.clif_type(pointer_type));
                local_vars.insert(name.clone(), var);
            }

            let param_names: HashSet<&str> = func
                .params
                .iter()
                .map(|param| param.name.as_str())
                .collect();
            let mut bound_param_values = Vec::with_capacity(func.params.len());
            for (index, param) in func.params.iter().enumerate() {
                let var = *local_vars.get(&param.name).ok_or_else(|| {
                    format!("missing local variable for parameter `{}`", param.name)
                })?;
                let entry_value = *param_block_values.get(index).ok_or_else(|| {
                    format!(
                        "missing entry block parameter {} while compiling `{}`",
                        index, emitted_name
                    )
                })?;
                let value = if let Some(raw_bits) =
                    specialization.and_then(|spec| spec.stable_bits_for(index))
                {
                    constant_value_from_call_cache_bits(
                        &mut builder,
                        layout.params.get(index).copied().unwrap_or(JitType::Int {
                            bits: 32,
                            signed: true,
                        }),
                        raw_bits,
                        mem_flags,
                    )?
                } else {
                    entry_value
                };
                builder.def_var(var, value);
                bound_param_values.push(value);
            }
            for (name, ty) in &layout.local_types {
                if param_names.contains(name.as_str()) {
                    continue;
                }
                let var = *local_vars
                    .get(name)
                    .ok_or_else(|| format!("missing local variable for `{}`", name))?;
                let zero = default_value(&mut builder, *ty, pointer_type);
                builder.def_var(var, zero);
            }

            let mut values = HashMap::new();
            for (index, param) in func.params.iter().enumerate() {
                values.insert(param.value, bound_param_values[index]);
            }

            for block in &func.blocks {
                let cl_block = *blocks
                    .get(&block.id)
                    .ok_or_else(|| format!("missing JIT block {}", block.id.0))?;
                if block.id != func.entry {
                    builder.switch_to_block(cl_block);
                }

                for instr in &block.instructions {
                    let value = self.emit_instruction(
                        &mut builder,
                        &layout,
                        &local_vars,
                        &values,
                        instr,
                        mem_flags,
                    )?;
                    values.insert(instr.result, value);
                }

                self.emit_terminator(
                    &mut builder,
                    &layout,
                    &blocks,
                    &values,
                    &block.terminator,
                    mem_flags,
                    &mut seen_predecessors,
                    &predecessor_totals,
                )?;
            }

            builder.seal_all_blocks();
            builder.finalize();
        }

        self.module
            .define_function(func_id, &mut ctx)
            .map_err(|e| {
                format!(
                    "failed to define JIT function `{}`: {e}\ncranelift ir:\n{}",
                    emitted_name,
                    ctx.func.display()
                )
            })?;
        self.module.clear_context(&mut ctx);
        Ok(())
    }

    fn emit_instruction(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        layout: &FunctionLayout,
        local_vars: &HashMap<String, Variable>,
        values: &HashMap<ValueId, Value>,
        instr: &Instruction,
        mem_flags: cranelift_codegen::ir::MemFlags,
    ) -> Result<Value, String> {
        let pointer_type = self.module.target_config().pointer_type();
        let result_ty = value_type(layout, instr.result);
        match &instr.op {
            Op::ConstInt(value) => Ok(builder
                .ins()
                .iconst(result_ty.clif_type(pointer_type), *value)),
            Op::ConstFloat(value) => match result_ty {
                JitType::Float32 => Ok(builder.ins().f32const(Ieee32::with_float(*value as f32))),
                _ => Ok(builder.ins().f64const(Ieee64::with_float(*value))),
            },
            Op::ConstBool(value) => Ok(builder
                .ins()
                .iconst(result_ty.clif_type(pointer_type), i64::from(*value))),
            Op::ConstString(value) => {
                let data_id = self.string_data_id(value)?;
                let gv = self.module.declare_data_in_func(data_id, builder.func);
                Ok(builder.ins().symbol_value(pointer_type, gv))
            }
            Op::Unit => Ok(default_value(builder, JitType::Unit, pointer_type)),
            Op::Copy(value) => lookup_value(values, *value),
            Op::LoadLocal(name) => {
                if let Some(func_id) = self.func_ids.get(name) {
                    let func_ref = self.module.declare_func_in_func(*func_id, builder.func);
                    Ok(builder.ins().func_addr(pointer_type, func_ref))
                } else {
                    let var = *local_vars
                        .get(name)
                        .ok_or_else(|| format!("unknown local `{name}` in JIT load"))?;
                    let local_ty = layout.local_types.get(name).copied().unwrap_or(result_ty);
                    let value = builder.use_var(var);
                    self.coerce_value(builder, value, local_ty, result_ty, mem_flags)
                }
            }
            Op::StoreLocal { name, value } => {
                let var = *local_vars
                    .get(name)
                    .ok_or_else(|| format!("unknown local `{name}` in JIT store"))?;
                let source_ty = value_type(layout, *value);
                let target_ty = layout.local_types.get(name).copied().unwrap_or(source_ty);
                let value = self.coerce_value(
                    builder,
                    lookup_value(values, *value)?,
                    source_ty,
                    target_ty,
                    mem_flags,
                )?;
                builder.def_var(var, value);
                Ok(value)
            }
            Op::Alloca { name, ty } | Op::ArcAlloc { name, ty } => {
                let var = *local_vars
                    .get(name)
                    .ok_or_else(|| format!("unknown local `{name}` in JIT alloca"))?;
                let local_ty = layout
                    .local_types
                    .get(name)
                    .copied()
                    .or_else(|| infer_jit_type_from_type_id(*ty))
                    .unwrap_or(JitType::Int {
                        bits: 32,
                        signed: true,
                    });
                let zero = default_value(builder, local_ty, pointer_type);
                builder.def_var(var, zero);
                Ok(default_value(builder, result_ty, pointer_type))
            }
            Op::ArcRetain { value } => {
                let source = lookup_value(values, *value)?;
                if value_type(layout, *value) == JitType::OpaquePtr {
                    let fn_id = self.runtime_func_id(
                        RT_ARRAY_RETAIN,
                        &[JitType::OpaquePtr],
                        Some(JitType::OpaquePtr),
                    )?;
                    let fn_ref = self.module.declare_func_in_func(fn_id, builder.func);
                    let call_inst = builder.ins().call(fn_ref, &[source]);
                    Ok(builder.inst_results(call_inst)[0])
                } else {
                    Ok(source)
                }
            }
            Op::ArcRelease { .. } => Ok(default_value(builder, result_ty, pointer_type)),
            Op::StackDrop { value } => {
                let val_ty = value_type(layout, *value);
                if val_ty == JitType::Str {
                    if let Ok(arg_val) = lookup_value(values, *value) {
                        let free_func = self.runtime_func_id(RT_FREE, &[JitType::Str], None)?;
                        let free_ref = self.module.declare_func_in_func(free_func, builder.func);
                        builder.ins().call(free_ref, &[arg_val]);
                    }
                } else if let Some(sname) = layout.value_struct_names.get(value) {
                    let hook1 = format!("__agam_drop_{}", sname);
                    let hook2 = format!("drop_{}", sname);
                    let drop_fn = if self.func_ids.contains_key(&hook1) {
                        Some(hook1)
                    } else if self.func_ids.contains_key(&hook2) {
                        Some(hook2)
                    } else {
                        None
                    };
                    if let Some(target) = drop_fn {
                        if let Some(func_id) = self.func_ids.get(&target).copied() {
                            let source_ty = value_type(layout, *value);
                            let user_param_tys =
                                self.layouts.get(&target).map(|l| l.params.clone());
                            let target_ty = user_param_tys
                                .as_ref()
                                .and_then(|p| p.get(0).copied())
                                .unwrap_or(source_ty);
                            if let Ok(raw_val) = lookup_value(values, *value) {
                                let arg_val = self.coerce_value(
                                    builder, raw_val, source_ty, target_ty, mem_flags,
                                )?;
                                let func_ref =
                                    self.module.declare_func_in_func(func_id, builder.func);
                                builder.ins().call(func_ref, &[arg_val]);
                            }
                        }
                    }
                }
                Ok(default_value(builder, result_ty, pointer_type))
            }
            Op::BinOp { op, left, right } => {
                let left_ty = value_type(layout, *left);
                let right_ty = value_type(layout, *right);
                let operand_ty = binop_operand_type(*op, left_ty, right_ty, result_ty);
                let left_val = self.coerce_value(
                    builder,
                    lookup_value(values, *left)?,
                    left_ty,
                    operand_ty,
                    mem_flags,
                )?;
                let right_val = self.coerce_value(
                    builder,
                    lookup_value(values, *right)?,
                    right_ty,
                    operand_ty,
                    mem_flags,
                )?;
                if *op == MirBinOp::Add && result_ty == JitType::Str {
                    let concat_func = self.runtime_func_id(
                        RT_STR_CONCAT,
                        &[JitType::Str, JitType::Str],
                        Some(JitType::Str),
                    )?;
                    let concat_ref = self.module.declare_func_in_func(concat_func, builder.func);
                    let call_inst = builder.ins().call(concat_ref, &[left_val, right_val]);
                    Ok(builder.inst_results(call_inst)[0])
                } else {
                    emit_binop(
                        builder, *op, left_val, right_val, operand_ty, operand_ty, result_ty,
                    )
                }
            }
            Op::UnOp { op, operand } => {
                let operand_val = lookup_value(values, *operand)?;
                let operand_ty = value_type(layout, *operand);
                emit_unop(builder, *op, operand_val, operand_ty, result_ty)
            }
            Op::Call { callee, args } => {
                if is_print_builtin(callee) {
                    self.emit_print_call(builder, layout, values, args)?;
                    Ok(default_value(builder, result_ty, pointer_type))
                } else if callee == "len"
                    && args.len() == 1
                    && value_type(layout, args[0]) == JitType::Str
                {
                    let str_val = lookup_value(values, args[0])?;
                    let i64_ty = JitType::Int {
                        bits: 64,
                        signed: true,
                    };
                    let len_func =
                        self.runtime_func_id(RT_STR_LEN, &[JitType::Str], Some(i64_ty))?;
                    let len_ref = self.module.declare_func_in_func(len_func, builder.func);
                    let call_inst = builder.ins().call(len_ref, &[str_val]);
                    let len64 = builder.inst_results(call_inst)[0];
                    self.coerce_value(builder, len64, i64_ty, result_ty, mem_flags)
                } else if let Some(var) = local_vars.get(callee) {
                    let func_ptr = builder.use_var(*var);
                    let mut lowered_args = Vec::with_capacity(args.len());
                    let mut sig = self.module.make_signature();
                    for arg in args {
                        let source_ty = value_type(layout, *arg);
                        sig.params.push(cranelift_codegen::ir::AbiParam::new(
                            source_ty.clif_type(pointer_type),
                        ));
                        let value = lookup_value(values, *arg)?;
                        lowered_args.push(value);
                    }
                    if result_ty != JitType::Unit {
                        sig.returns.push(cranelift_codegen::ir::AbiParam::new(
                            result_ty.clif_type(pointer_type),
                        ));
                    }
                    let sig_ref = builder.import_signature(sig);
                    let call_inst = builder
                        .ins()
                        .call_indirect(sig_ref, func_ptr, &lowered_args);
                    if result_ty == JitType::Unit {
                        Ok(default_value(builder, result_ty, pointer_type))
                    } else {
                        let res_val = builder.inst_results(call_inst)[0];
                        Ok(res_val)
                    }
                } else {
                    let user_param_tys =
                        self.layouts.get(callee).map(|layout| layout.params.clone());
                    let builtin_param_tys = builtin_arg_types(callee);
                    let func_ref = if let Some(func_id) = self.func_ids.get(callee) {
                        self.module.declare_func_in_func(*func_id, builder.func)
                    } else if builtin_signature(callee).is_some() {
                        let builtin_id = self.builtin_func_id(callee)?;
                        self.module.declare_func_in_func(builtin_id, builder.func)
                    } else {
                        return Err(format!("unsupported JIT call target `{callee}`"));
                    };
                    let mut lowered_args = Vec::with_capacity(args.len());
                    for (index, arg) in args.iter().enumerate() {
                        let source_ty = value_type(layout, *arg);
                        let target_ty = user_param_tys
                            .as_ref()
                            .and_then(|params| params.get(index).copied())
                            .or_else(|| {
                                builtin_param_tys
                                    .as_ref()
                                    .and_then(|params| params.get(index).copied())
                            })
                            .unwrap_or(source_ty);
                        let value = self.coerce_value(
                            builder,
                            lookup_value(values, *arg)?,
                            source_ty,
                            target_ty,
                            mem_flags,
                        )?;
                        lowered_args.push(value);
                    }
                    if self.should_emit_cached_call(callee, args.len(), result_ty) {
                        self.emit_cached_call(
                            builder,
                            callee,
                            func_ref,
                            &lowered_args,
                            user_param_tys.as_deref().ok_or_else(|| {
                                format!("missing JIT parameter layout for cached call `{callee}`")
                            })?,
                            result_ty,
                            mem_flags,
                        )
                    } else if let Some(param_tys) = user_param_tys.as_deref() {
                        self.emit_specialized_or_generic_call(
                            builder,
                            callee,
                            func_ref,
                            &lowered_args,
                            param_tys,
                            result_ty,
                            mem_flags,
                        )
                    } else {
                        Ok(self.emit_direct_call_result(
                            builder,
                            func_ref,
                            &lowered_args,
                            result_ty,
                        ))
                    }
                }
            }
            Op::GetField { object, field } => {
                let field_index = self
                    .struct_layouts
                    .values()
                    .find_map(|sl| sl.fields.iter().position(|f| f == field))
                    .unwrap_or(0) as u32;
                let result_ty = value_type(layout, instr.result);
                let fallback_slot = EnumPayloadSlot {
                    offset_bits: (field_index as u16).saturating_mul(32),
                    width_bits: enum_payload_slot_width(result_ty),
                    ty: result_ty,
                };
                let slot = layout
                    .enum_payload_slots
                    .get(object)
                    .and_then(|slots| slots.get(field_index as usize).copied())
                    .unwrap_or(fallback_slot);
                if slot.width_bits == 0 {
                    return Ok(default_value(builder, result_ty, pointer_type));
                }
                let packed = enum_value_as_pack(
                    builder,
                    lookup_value(values, *object)?,
                    value_type(layout, *object),
                    pointer_type,
                )?;
                let shifted = if slot.offset_bits == 0 {
                    packed
                } else {
                    builder.ins().ushr_imm(packed, i64::from(slot.offset_bits))
                };
                let bits = mask_low_bits(builder, shifted, slot.width_bits);
                enum_bits_to_payload_value(builder, bits, result_ty, mem_flags, pointer_type)
            }
            Op::GetIndex { object, index } => {
                let obj = lookup_value(values, *object)?;
                if value_type(layout, *object) == JitType::OpaquePtr {
                    let idx_ty = value_type(layout, *index);
                    let i64_ty = JitType::Int {
                        bits: 64,
                        signed: true,
                    };
                    let idx64 = self.coerce_value(
                        builder,
                        lookup_value(values, *index)?,
                        idx_ty,
                        i64_ty,
                        mem_flags,
                    )?;
                    let fn_id = self.runtime_func_id(
                        RT_ARRAY_GET,
                        &[JitType::OpaquePtr, i64_ty],
                        Some(i64_ty),
                    )?;
                    let fn_ref = self.module.declare_func_in_func(fn_id, builder.func);
                    let call_inst = builder.ins().call(fn_ref, &[obj, idx64]);
                    let raw64 = builder.inst_results(call_inst)[0];
                    if result_ty == JitType::Float64 {
                        Ok(builder.ins().bitcast(
                            types::F64,
                            cranelift_codegen::ir::MemFlags::new(),
                            raw64,
                        ))
                    } else if result_ty == JitType::Float32 {
                        let tmp32 = builder.ins().ireduce(types::I32, raw64);
                        Ok(builder.ins().bitcast(
                            types::F32,
                            cranelift_codegen::ir::MemFlags::new(),
                            tmp32,
                        ))
                    } else {
                        self.coerce_value(builder, raw64, i64_ty, result_ty, mem_flags)
                    }
                } else {
                    Ok(obj)
                }
            }
            Op::StoreIndex {
                object,
                index,
                value,
            } => {
                let obj = lookup_value(values, *object)?;
                let idx_ty = value_type(layout, *index);
                let val_ty = value_type(layout, *value);
                let i64_ty = JitType::Int {
                    bits: 64,
                    signed: true,
                };
                let idx64 = self.coerce_value(
                    builder,
                    lookup_value(values, *index)?,
                    idx_ty,
                    i64_ty,
                    mem_flags,
                )?;
                let raw_val = lookup_value(values, *value)?;
                if value_type(layout, *object) == JitType::OpaquePtr {
                    let val64 = if val_ty == JitType::Float64 {
                        builder.ins().bitcast(
                            types::I64,
                            cranelift_codegen::ir::MemFlags::new(),
                            raw_val,
                        )
                    } else if val_ty == JitType::Float32 {
                        let b32 = builder.ins().bitcast(
                            types::I32,
                            cranelift_codegen::ir::MemFlags::new(),
                            raw_val,
                        );
                        builder.ins().uextend(types::I64, b32)
                    } else {
                        self.coerce_value(builder, raw_val, val_ty, i64_ty, mem_flags)?
                    };
                    let fn_id = self.runtime_func_id(
                        RT_ARRAY_SET,
                        &[JitType::OpaquePtr, i64_ty, i64_ty],
                        None,
                    )?;
                    let fn_ref = self.module.declare_func_in_func(fn_id, builder.func);
                    builder.ins().call(fn_ref, &[obj, idx64, val64]);
                    Ok(raw_val)
                } else {
                    let elem_cl_ty = val_ty.clif_type(pointer_type);
                    let elem_bytes = i64::from(elem_cl_ty.bytes());
                    let ptr_int_ty = JitType::Int {
                        bits: pointer_type.bits() as u16,
                        signed: false,
                    };
                    let base_ptr = self.coerce_value(
                        builder,
                        obj,
                        value_type(layout, *object),
                        ptr_int_ty,
                        mem_flags,
                    )?;
                    let idx_ptr = self.coerce_value(builder, idx64, i64_ty, ptr_int_ty, mem_flags)?;
                    let offset = builder.ins().imul_imm(idx_ptr, elem_bytes);
                    let addr = builder.ins().iadd(base_ptr, offset);
                    builder.ins().store(mem_flags, raw_val, addr, 0);
                    Ok(raw_val)
                }
            }
            Op::ArrayAlloc { elem_ty, len, cap } => {
                let i64_ty = JitType::Int {
                    bits: 64,
                    signed: true,
                };
                let len64 = self.coerce_value(
                    builder,
                    lookup_value(values, *len)?,
                    value_type(layout, *len),
                    i64_ty,
                    mem_flags,
                )?;
                let cap64 = self.coerce_value(
                    builder,
                    lookup_value(values, *cap)?,
                    value_type(layout, *cap),
                    i64_ty,
                    mem_flags,
                )?;
                let elem_size = agam_mir::ir::scalar_elem_byte_size(*elem_ty);
                let es64 = builder.ins().iconst(types::I64, elem_size);
                let fn_id = self.runtime_func_id(
                    RT_ARRAY_ALLOC,
                    &[i64_ty, i64_ty, i64_ty],
                    Some(JitType::OpaquePtr),
                )?;
                let fn_ref = self.module.declare_func_in_func(fn_id, builder.func);
                let call_inst = builder.ins().call(fn_ref, &[len64, cap64, es64]);
                Ok(builder.inst_results(call_inst)[0])
            }
            Op::ArrayLen { object } => {
                let i64_ty = JitType::Int {
                    bits: 64,
                    signed: true,
                };
                let obj = lookup_value(values, *object)?;
                let fn_id =
                    self.runtime_func_id(RT_ARRAY_LEN, &[JitType::OpaquePtr], Some(i64_ty))?;
                let fn_ref = self.module.declare_func_in_func(fn_id, builder.func);
                let call_inst = builder.ins().call(fn_ref, &[obj]);
                let len64 = builder.inst_results(call_inst)[0];
                self.coerce_value(builder, len64, i64_ty, result_ty, mem_flags)
            }
            Op::BoundsCheck { index, len } => {
                let i64_ty = JitType::Int {
                    bits: 64,
                    signed: true,
                };
                let idx64 = self.coerce_value(
                    builder,
                    lookup_value(values, *index)?,
                    value_type(layout, *index),
                    i64_ty,
                    mem_flags,
                )?;
                let len64 = self.coerce_value(
                    builder,
                    lookup_value(values, *len)?,
                    value_type(layout, *len),
                    i64_ty,
                    mem_flags,
                )?;
                let oob = builder
                    .ins()
                    .icmp(IntCC::UnsignedGreaterThanOrEqual, idx64, len64);
                let oob_block = builder.create_block();
                let ok_block = builder.create_block();
                builder.ins().brif(oob, oob_block, &[], ok_block, &[]);

                builder.switch_to_block(oob_block);
                builder.seal_block(oob_block);
                let fn_id = self.runtime_func_id(RT_BOUNDS_PANIC, &[i64_ty, i64_ty], None)?;
                let fn_ref = self.module.declare_func_in_func(fn_id, builder.func);
                builder.ins().call(fn_ref, &[idx64, len64]);
                builder.ins().jump(ok_block, &[]);

                builder.switch_to_block(ok_block);
                builder.seal_block(ok_block);
                Ok(default_value(builder, result_ty, pointer_type))
            }
            Op::EnsureUnique { object, .. } => {
                let obj = lookup_value(values, *object)?;
                let fn_id = self.runtime_func_id(
                    RT_ARRAY_ENSURE_UNIQUE,
                    &[JitType::OpaquePtr],
                    Some(JitType::OpaquePtr),
                )?;
                let fn_ref = self.module.declare_func_in_func(fn_id, builder.func);
                let call_inst = builder.ins().call(fn_ref, &[obj]);
                Ok(builder.inst_results(call_inst)[0])
            }
            Op::Phi(_) => {
                Err("MIR phi nodes are not yet supported by the Cranelift JIT slice".into())
            }
            Op::Cast {
                value: value_id,
                target_ty,
            } => {
                let value = lookup_value(values, *value_id)?;
                let source_ty = value_type(layout, *value_id);
                let target_ty = infer_jit_type_from_type_id(*target_ty).unwrap_or(result_ty);
                if target_ty == JitType::Str && source_ty != JitType::Str {
                    match source_ty {
                        JitType::Int { .. } => {
                            let i64_ty = JitType::Int {
                                bits: 64,
                                signed: true,
                            };
                            let val64 =
                                self.coerce_value(builder, value, source_ty, i64_ty, mem_flags)?;
                            let fn_id =
                                self.runtime_func_id(RT_INT_TO_STR, &[i64_ty], Some(JitType::Str))?;
                            let fn_ref = self.module.declare_func_in_func(fn_id, builder.func);
                            let call_inst = builder.ins().call(fn_ref, &[val64]);
                            Ok(builder.inst_results(call_inst)[0])
                        }
                        JitType::Float32 | JitType::Float64 => {
                            let val64 = self.coerce_value(
                                builder,
                                value,
                                source_ty,
                                JitType::Float64,
                                mem_flags,
                            )?;
                            let fn_id = self.runtime_func_id(
                                RT_FLOAT_TO_STR,
                                &[JitType::Float64],
                                Some(JitType::Str),
                            )?;
                            let fn_ref = self.module.declare_func_in_func(fn_id, builder.func);
                            let call_inst = builder.ins().call(fn_ref, &[val64]);
                            Ok(builder.inst_results(call_inst)[0])
                        }
                        JitType::Bool => {
                            let fn_id = self.runtime_func_id(
                                RT_BOOL_TO_STR,
                                &[JitType::Bool],
                                Some(JitType::Str),
                            )?;
                            let fn_ref = self.module.declare_func_in_func(fn_id, builder.func);
                            let call_inst = builder.ins().call(fn_ref, &[value]);
                            Ok(builder.inst_results(call_inst)[0])
                        }
                        _ => emit_cast(
                            builder,
                            value,
                            source_ty,
                            target_ty,
                            mem_flags,
                            pointer_type,
                        ),
                    }
                } else {
                    emit_cast(
                        builder,
                        value,
                        source_ty,
                        target_ty,
                        mem_flags,
                        pointer_type,
                    )
                }
            }
            Op::EffectPerform { .. } => {
                Err("MIR effect perform is not yet supported by the Cranelift JIT slice".into())
            }
            Op::HandleWith { .. } => {
                Err("MIR handle-with is not yet supported by the Cranelift JIT slice".into())
            }
            Op::GpuKernelLaunch { .. } => {
                Err("GPU kernel launch is not supported by the Cranelift JIT slice".into())
            }
            Op::GpuSharedAlloc { .. } => Err(
                "GPU shared-memory allocation is not supported by the Cranelift JIT slice".into(),
            ),
            Op::GpuIntrinsic { .. } => {
                Err("GPU intrinsics are not supported by the Cranelift JIT slice".into())
            }
            Op::InlineAsm { .. } => {
                Err("Inline assembly is not supported by the Cranelift JIT slice".into())
            }
            Op::EnumConstruct { tag, payload } => emit_enum_construct(
                builder,
                layout,
                values,
                instr.result,
                *tag,
                payload,
                mem_flags,
                pointer_type,
            ),
            Op::EnumTag(value) => {
                let packed = enum_value_as_pack(
                    builder,
                    lookup_value(values, *value)?,
                    value_type(layout, *value),
                    pointer_type,
                )?;
                Ok(builder.ins().ireduce(types::I32, packed))
            }
            Op::EnumPayload { value, field_index } => emit_enum_payload(
                builder,
                layout,
                values,
                instr.result,
                *value,
                *field_index,
                mem_flags,
                pointer_type,
            ),
            Op::StructConstruct { fields, .. } => {
                let payload_ids: Vec<ValueId> = fields.iter().map(|(_, v)| *v).collect();
                emit_struct_construct(
                    builder,
                    layout,
                    values,
                    instr.result,
                    &payload_ids,
                    mem_flags,
                    pointer_type,
                )
            }
            Op::Syscall { .. } => {
                emit_jit_syscall_warning();
                Err(format_jit_syscall_warning())
            }
        }
    }

    fn emit_terminator(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        layout: &FunctionLayout,
        blocks: &HashMap<BlockId, cranelift_codegen::ir::Block>,
        values: &HashMap<ValueId, Value>,
        terminator: &Terminator,
        mem_flags: cranelift_codegen::ir::MemFlags,
        seen_predecessors: &mut HashMap<BlockId, usize>,
        predecessor_totals: &HashMap<BlockId, usize>,
    ) -> Result<(), String> {
        match terminator {
            Terminator::Return(value) => {
                if layout.return_ty == JitType::Unit {
                    builder.ins().return_(&[]);
                } else {
                    let source_ty = value_type(layout, *value);
                    let value = self.coerce_value(
                        builder,
                        lookup_value(values, *value)?,
                        source_ty,
                        layout.return_ty,
                        mem_flags,
                    )?;
                    builder.ins().return_(&[value]);
                }
            }
            Terminator::ReturnVoid => {
                builder.ins().return_(&[]);
            }
            Terminator::Jump(block) => {
                let target = *blocks
                    .get(block)
                    .ok_or_else(|| format!("missing JIT jump target {}", block.0))?;
                builder.ins().jump(target, &[]);
                note_predecessor(
                    builder,
                    *block,
                    target,
                    seen_predecessors,
                    predecessor_totals,
                );
            }
            Terminator::Branch {
                condition,
                then_block,
                else_block,
            } => {
                let then_block_id = *then_block;
                let else_block_id = *else_block;
                let condition_id = *condition;
                let condition = lookup_value(values, condition_id)?;
                let then_block = *blocks
                    .get(then_block)
                    .ok_or_else(|| format!("missing JIT branch target {}", then_block.0))?;
                let else_block = *blocks
                    .get(else_block)
                    .ok_or_else(|| format!("missing JIT branch target {}", else_block.0))?;
                let condition = self.coerce_value(
                    builder,
                    condition,
                    value_type(layout, condition_id),
                    JitType::Bool,
                    mem_flags,
                )?;
                builder
                    .ins()
                    .brif(condition, then_block, &[], else_block, &[]);
                note_predecessor(
                    builder,
                    then_block_id,
                    then_block,
                    seen_predecessors,
                    predecessor_totals,
                );
                note_predecessor(
                    builder,
                    else_block_id,
                    else_block,
                    seen_predecessors,
                    predecessor_totals,
                );
            }
            Terminator::Switch {
                discriminant,
                cases,
                default,
            } => {
                let discriminant_id = *discriminant;
                let source_ty = value_type(layout, discriminant_id);
                let compare_ty = if matches!(source_ty, JitType::Int { .. } | JitType::Bool) {
                    source_ty
                } else {
                    JitType::Int {
                        bits: 64,
                        signed: true,
                    }
                };
                let discriminant = self.coerce_value(
                    builder,
                    lookup_value(values, discriminant_id)?,
                    source_ty,
                    compare_ty,
                    mem_flags,
                )?;
                let default_block = *blocks
                    .get(default)
                    .ok_or_else(|| format!("missing JIT switch default target {}", default.0))?;

                if cases.is_empty() {
                    builder.ins().jump(default_block, &[]);
                    note_predecessor(
                        builder,
                        *default,
                        default_block,
                        seen_predecessors,
                        predecessor_totals,
                    );
                    return Ok(());
                }

                for (index, (case_value, case_block_id)) in cases.iter().enumerate() {
                    let case_block = *blocks.get(case_block_id).ok_or_else(|| {
                        format!("missing JIT switch case target {}", case_block_id.0)
                    })?;
                    let case_constant = builder.ins().iconst(
                        compare_ty.clif_type(self.module.target_config().pointer_type()),
                        *case_value,
                    );
                    let matches = builder
                        .ins()
                        .icmp(IntCC::Equal, discriminant, case_constant);
                    let is_last = index + 1 == cases.len();
                    if is_last {
                        builder
                            .ins()
                            .brif(matches, case_block, &[], default_block, &[]);
                        note_predecessor(
                            builder,
                            *case_block_id,
                            case_block,
                            seen_predecessors,
                            predecessor_totals,
                        );
                        note_predecessor(
                            builder,
                            *default,
                            default_block,
                            seen_predecessors,
                            predecessor_totals,
                        );
                    } else {
                        let next_case_block = builder.create_block();
                        builder
                            .ins()
                            .brif(matches, case_block, &[], next_case_block, &[]);
                        note_predecessor(
                            builder,
                            *case_block_id,
                            case_block,
                            seen_predecessors,
                            predecessor_totals,
                        );
                        builder.seal_block(next_case_block);
                        builder.switch_to_block(next_case_block);
                    }
                }
            }
            Terminator::Unreachable => {
                builder
                    .ins()
                    .trap(cranelift_codegen::ir::TrapCode::unwrap_user(1));
            }
        }
        Ok(())
    }

    fn emit_print_call(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        layout: &FunctionLayout,
        values: &HashMap<ValueId, Value>,
        args: &[ValueId],
    ) -> Result<(), String> {
        for (idx, arg) in args.iter().enumerate() {
            if idx > 0 {
                let space_fn = self.runtime_func_id(RT_PRINT_SPACE, &[], None)?;
                let space_ref = self.module.declare_func_in_func(space_fn, builder.func);
                builder.ins().call(space_ref, &[]);
            }
            let value = lookup_value(values, *arg)?;
            let ty = value_type(layout, *arg);
            match ty {
                JitType::Float32 | JitType::Float64 => {
                    let func = self.runtime_func_id(RT_PRINT_F64, &[JitType::Float64], None)?;
                    let func_ref = self.module.declare_func_in_func(func, builder.func);
                    let float = if ty == JitType::Float32 {
                        builder.ins().fpromote(types::F64, value)
                    } else {
                        value
                    };
                    builder.ins().call(func_ref, &[float]);
                }
                JitType::Str | JitType::OpaquePtr => {
                    let func = self.runtime_func_id(RT_PRINT_STR, &[JitType::Str], None)?;
                    let func_ref = self.module.declare_func_in_func(func, builder.func);
                    builder.ins().call(func_ref, &[value]);
                }
                JitType::Bool => {
                    let func = self.runtime_func_id(RT_PRINT_BOOL, &[JitType::Bool], None)?;
                    let func_ref = self.module.declare_func_in_func(func, builder.func);
                    builder.ins().call(func_ref, &[value]);
                }
                JitType::Unit => {}
                JitType::Int { signed, .. } => {
                    let normalized = normalize_int(builder, value, ty, 64, signed);
                    let symbol = if signed { RT_PRINT_I64 } else { RT_PRINT_U64 };
                    let func =
                        self.runtime_func_id(symbol, &[JitType::Int { bits: 64, signed }], None)?;
                    let func_ref = self.module.declare_func_in_func(func, builder.func);
                    builder.ins().call(func_ref, &[normalized]);
                }
            }
        }

        let newline = self.runtime_func_id(RT_PRINT_NEWLINE, &[], None)?;
        let newline_ref = self.module.declare_func_in_func(newline, builder.func);
        builder.ins().call(newline_ref, &[]);
        Ok(())
    }

    fn emit_direct_call_result(
        &self,
        builder: &mut FunctionBuilder<'_>,
        func_ref: cranelift_codegen::ir::FuncRef,
        lowered_args: &[Value],
        result_ty: JitType,
    ) -> Value {
        let pointer_type = self.module.target_config().pointer_type();
        let call = builder.ins().call(func_ref, lowered_args);
        let results = builder.inst_results(call);
        if results.is_empty() {
            default_value(builder, result_ty, pointer_type)
        } else {
            results[0]
        }
    }

    fn should_emit_cached_call(&self, callee: &str, arg_count: usize, result_ty: JitType) -> bool {
        self.call_cache_plan.slot_for(callee).is_some()
            && arg_count <= MAX_CALL_CACHE_ARGS
            && supports_call_cache_type(result_ty)
    }

    fn emit_specialized_or_generic_call(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        callee: &str,
        generic_func_ref: cranelift_codegen::ir::FuncRef,
        lowered_args: &[Value],
        param_tys: &[JitType],
        result_ty: JitType,
        mem_flags: cranelift_codegen::ir::MemFlags,
    ) -> Result<Value, String> {
        let pointer_type = self.module.target_config().pointer_type();
        let Some(specializations) = self.specializations.by_function.get(callee).cloned() else {
            return Ok(self.emit_direct_call_result(
                builder,
                generic_func_ref,
                lowered_args,
                result_ty,
            ));
        };
        let Some(slot) = self.call_cache_plan.slot_for(callee) else {
            return Ok(self.emit_direct_call_result(
                builder,
                generic_func_ref,
                lowered_args,
                result_ty,
            ));
        };

        let applicable_specializations: Vec<_> = specializations
            .into_iter()
            .filter_map(|specialization| {
                let specialized_id = self.func_ids.get(&specialization.clone_name).copied()?;
                if specialization.stable_values.is_empty()
                    || !specialization.stable_values.iter().all(|stable| {
                        stable.index < lowered_args.len() && stable.index < param_tys.len()
                    })
                {
                    return None;
                }
                Some((specialization, specialized_id))
            })
            .collect();
        if applicable_specializations.is_empty() {
            return Ok(self.emit_direct_call_result(
                builder,
                generic_func_ref,
                lowered_args,
                result_ty,
            ));
        }

        let specialization_hit_id = self.runtime_func_id(
            RT_SPECIALIZATION_HIT,
            &[
                JitType::Int {
                    bits: 32,
                    signed: true,
                },
                JitType::Int {
                    bits: 32,
                    signed: true,
                },
            ],
            None,
        )?;
        let specialization_hit_ref = self
            .module
            .declare_func_in_func(specialization_hit_id, builder.func);
        let specialization_fallback_id = self.runtime_func_id(
            RT_SPECIALIZATION_FALLBACK,
            &[
                JitType::Int {
                    bits: 32,
                    signed: true,
                },
                JitType::Int {
                    bits: 32,
                    signed: true,
                },
            ],
            None,
        )?;
        let specialization_fallback_ref = self
            .module
            .declare_func_in_func(specialization_fallback_id, builder.func);
        let specialization_enabled_id = self.runtime_func_id(
            RT_SPECIALIZATION_ENABLED,
            &[
                JitType::Int {
                    bits: 32,
                    signed: true,
                },
                JitType::Int {
                    bits: 32,
                    signed: true,
                },
            ],
            Some(JitType::Bool),
        )?;
        let specialization_enabled_ref = self
            .module
            .declare_func_in_func(specialization_enabled_id, builder.func);
        let slot_value = builder.ins().iconst(types::I32, slot as i64);
        let guard_entry_block = builder.create_block();
        let generic_block = builder.create_block();
        let cont_block = builder.create_block();
        builder.append_block_param(cont_block, result_ty.clif_type(pointer_type));
        builder.ins().jump(guard_entry_block, &[]);
        builder.seal_block(guard_entry_block);
        let mut current_guard_block = guard_entry_block;

        for (index, (specialization, specialized_id)) in
            applicable_specializations.iter().enumerate()
        {
            builder.switch_to_block(current_guard_block);

            let specialized_func_ref = self
                .module
                .declare_func_in_func(*specialized_id, builder.func);
            let specialization_index_value = builder
                .ins()
                .iconst(types::I32, specialization.feedback_index as i64);
            let enabled_call = builder.ins().call(
                specialization_enabled_ref,
                &[slot_value, specialization_index_value],
            );
            let enabled = builder.inst_results(enabled_call)[0];
            let enabled_guard = builder.ins().icmp_imm(IntCC::NotEqual, enabled, 0);
            let enabled_block = builder.create_block();
            let specialized_block = builder.create_block();
            let fallback_block = builder.create_block();
            let next_block = if index + 1 < applicable_specializations.len() {
                builder.create_block()
            } else {
                generic_block
            };
            builder
                .ins()
                .brif(enabled_guard, enabled_block, &[], next_block, &[]);
            builder.seal_block(enabled_block);
            builder.switch_to_block(enabled_block);

            let mut guard = None;
            for stable in &specialization.stable_values {
                let arg = lowered_args[stable.index];
                let param_ty = param_tys[stable.index];
                let bits = value_to_call_cache_bits(builder, arg, param_ty, mem_flags)?;
                let expected = builder.ins().iconst(types::I64, stable.raw_bits as i64);
                let matches = builder.ins().icmp(IntCC::Equal, bits, expected);
                guard = Some(match guard {
                    Some(current) => builder.ins().band(current, matches),
                    None => matches,
                });
            }
            let guard = guard.expect("applicable specialization must have a guard");

            builder
                .ins()
                .brif(guard, specialized_block, &[], fallback_block, &[]);
            builder.seal_block(specialized_block);
            builder.seal_block(fallback_block);

            builder.switch_to_block(specialized_block);
            builder.ins().call(
                specialization_hit_ref,
                &[slot_value, specialization_index_value],
            );
            let specialized_value = self.emit_direct_call_result(
                builder,
                specialized_func_ref,
                lowered_args,
                result_ty,
            );
            let specialized_args = [cranelift_codegen::ir::BlockArg::Value(specialized_value)];
            builder.ins().jump(cont_block, &specialized_args);

            builder.switch_to_block(fallback_block);
            builder.ins().call(
                specialization_fallback_ref,
                &[slot_value, specialization_index_value],
            );
            builder.ins().jump(next_block, &[]);

            if next_block != generic_block {
                builder.seal_block(next_block);
                current_guard_block = next_block;
            }
        }

        builder.switch_to_block(generic_block);
        let generic_value =
            self.emit_direct_call_result(builder, generic_func_ref, lowered_args, result_ty);
        let generic_args = [cranelift_codegen::ir::BlockArg::Value(generic_value)];
        builder.ins().jump(cont_block, &generic_args);
        builder.seal_block(generic_block);

        builder.switch_to_block(cont_block);
        builder.seal_block(cont_block);
        Ok(builder.block_params(cont_block)[0])
    }

    fn emit_cached_call(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        callee: &str,
        func_ref: cranelift_codegen::ir::FuncRef,
        lowered_args: &[Value],
        param_tys: &[JitType],
        result_ty: JitType,
        mem_flags: cranelift_codegen::ir::MemFlags,
    ) -> Result<Value, String> {
        let pointer_type = self.module.target_config().pointer_type();
        let slot = self
            .call_cache_plan
            .slot_for(callee)
            .ok_or_else(|| format!("missing JIT call-cache slot for `{callee}`"))?;
        let lookup = self.runtime_func_id(
            RT_MEMO_LOOKUP,
            &[
                JitType::Int {
                    bits: 32,
                    signed: true,
                },
                JitType::OpaquePtr,
                JitType::Int {
                    bits: 32,
                    signed: true,
                },
                JitType::OpaquePtr,
            ],
            Some(JitType::Bool),
        )?;
        let store = self.runtime_func_id(
            RT_MEMO_STORE,
            &[
                JitType::Int {
                    bits: 32,
                    signed: true,
                },
                JitType::OpaquePtr,
                JitType::Int {
                    bits: 32,
                    signed: true,
                },
                JitType::Int {
                    bits: 64,
                    signed: false,
                },
            ],
            None,
        )?;
        let lookup_ref = self.module.declare_func_in_func(lookup, builder.func);
        let store_ref = self.module.declare_func_in_func(store, builder.func);

        let args_ptr = if lowered_args.is_empty() {
            builder.ins().iconst(pointer_type, 0)
        } else {
            let args_slot = builder.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                (lowered_args.len() * 8) as u32,
                3,
            ));
            for (index, (arg, ty)) in lowered_args.iter().zip(param_tys.iter()).enumerate() {
                let bits = value_to_call_cache_bits(builder, *arg, *ty, mem_flags)?;
                builder
                    .ins()
                    .stack_store(bits, args_slot, (index * 8) as i32);
            }
            builder.ins().stack_addr(pointer_type, args_slot, 0)
        };
        let out_slot =
            builder.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 8, 3));
        let out_ptr = builder.ins().stack_addr(pointer_type, out_slot, 0);
        let slot_value = builder.ins().iconst(types::I32, i64::from(slot));
        let arg_count = builder.ins().iconst(types::I32, lowered_args.len() as i64);
        let hit = builder
            .ins()
            .call(lookup_ref, &[slot_value, args_ptr, arg_count, out_ptr]);
        let hit = builder.inst_results(hit)[0];

        let hit_block = builder.create_block();
        let miss_block = builder.create_block();
        let cont_block = builder.create_block();
        builder.append_block_param(cont_block, result_ty.clif_type(pointer_type));

        builder.ins().brif(hit, hit_block, &[], miss_block, &[]);
        builder.seal_block(hit_block);
        builder.seal_block(miss_block);

        builder.switch_to_block(hit_block);
        let cached_bits = builder.ins().stack_load(types::I64, out_slot, 0);
        let cached_value = call_cache_bits_to_value(builder, cached_bits, result_ty, mem_flags)?;
        let cached_args = [cranelift_codegen::ir::BlockArg::Value(cached_value)];
        builder.ins().jump(cont_block, &cached_args);

        builder.switch_to_block(miss_block);
        let miss_value = self.emit_specialized_or_generic_call(
            builder,
            callee,
            func_ref,
            lowered_args,
            param_tys,
            result_ty,
            mem_flags,
        )?;
        let result_bits = value_to_call_cache_bits(builder, miss_value, result_ty, mem_flags)?;
        builder
            .ins()
            .call(store_ref, &[slot_value, args_ptr, arg_count, result_bits]);
        let miss_args = [cranelift_codegen::ir::BlockArg::Value(miss_value)];
        builder.ins().jump(cont_block, &miss_args);

        builder.switch_to_block(cont_block);
        builder.seal_block(cont_block);
        Ok(builder.block_params(cont_block)[0])
    }

    fn coerce_value(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        value: Value,
        source_ty: JitType,
        target_ty: JitType,
        mem_flags: cranelift_codegen::ir::MemFlags,
    ) -> Result<Value, String> {
        let pointer_type = self.module.target_config().pointer_type();
        emit_cast(
            builder,
            value,
            source_ty,
            target_ty,
            mem_flags,
            pointer_type,
        )
    }

    fn builtin_func_id(&mut self, name: &str) -> Result<FuncId, String> {
        match name {
            "argc" => self.runtime_func_id(
                RT_ARGC,
                &[],
                Some(JitType::Int {
                    bits: 32,
                    signed: true,
                }),
            ),
            "argv" => self.runtime_func_id(
                RT_ARGV,
                &[JitType::Int {
                    bits: 32,
                    signed: true,
                }],
                Some(JitType::Str),
            ),
            "parse_int" => self.runtime_func_id(
                RT_PARSE_INT,
                &[JitType::Str],
                Some(JitType::Int {
                    bits: 32,
                    signed: true,
                }),
            ),
            "clock" => self.runtime_func_id(RT_CLOCK, &[], Some(JitType::Float64)),
            _ => Err(format!("unsupported JIT builtin `{name}`")),
        }
    }

    fn runtime_func_id(
        &mut self,
        name: &str,
        params: &[JitType],
        return_ty: Option<JitType>,
    ) -> Result<FuncId, String> {
        if let Some(func_id) = self.imported_funcs.get(name) {
            return Ok(*func_id);
        }

        let mut signature = self.module.make_signature();
        let pointer_type = self.module.target_config().pointer_type();
        signature.params.extend(
            params
                .iter()
                .map(|ty| AbiParam::new(ty.clif_type(pointer_type))),
        );
        if let Some(return_ty) = return_ty {
            signature
                .returns
                .push(AbiParam::new(return_ty.clif_type(pointer_type)));
        }

        let func_id = self
            .module
            .declare_function(name, Linkage::Import, &signature)
            .map_err(|e| format!("failed to declare runtime JIT import `{name}`: {e}"))?;
        self.imported_funcs.insert(name.to_string(), func_id);
        Ok(func_id)
    }

    fn string_data_id(&mut self, value: &str) -> Result<DataId, String> {
        if let Some(data_id) = self.string_data.get(value) {
            return Ok(*data_id);
        }

        let symbol = format!("__agam_jit_str_{}", self.next_string_id);
        self.next_string_id += 1;
        let data_id = self
            .module
            .declare_data(&symbol, Linkage::Local, false, false)
            .map_err(|e| format!("failed to declare JIT string data `{symbol}`: {e}"))?;

        let mut data = DataDescription::new();
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        data.define(bytes.into_boxed_slice());
        self.module
            .define_data(data_id, &data)
            .map_err(|e| format!("failed to define JIT string data `{symbol}`: {e}"))?;

        self.string_data.insert(value.to_string(), data_id);
        Ok(data_id)
    }

    fn signature_for(&self, layout: &FunctionLayout) -> cranelift_codegen::ir::Signature {
        let mut signature = self.module.make_signature();
        let pointer_type = self.module.target_config().pointer_type();
        signature.params.extend(
            layout
                .params
                .iter()
                .map(|ty| AbiParam::new(ty.clif_type(pointer_type))),
        );
        if layout.return_ty != JitType::Unit {
            signature
                .returns
                .push(AbiParam::new(layout.return_ty.clif_type(pointer_type)));
        }
        signature
    }
}

fn register_runtime_symbols(builder: &mut JITBuilder) {
    builder.symbol(RT_PRINT_I64, rt_print_i64 as *const u8);
    builder.symbol(RT_PRINT_U64, rt_print_u64 as *const u8);
    builder.symbol(RT_PRINT_F64, rt_print_f64 as *const u8);
    builder.symbol(RT_PRINT_STR, rt_print_str as *const u8);
    builder.symbol(RT_PRINT_BOOL, rt_print_bool as *const u8);
    builder.symbol(RT_PRINT_SPACE, rt_print_space as *const u8);
    builder.symbol(RT_PRINT_NEWLINE, rt_print_newline as *const u8);
    builder.symbol(RT_ARGC, rt_argc as *const u8);
    builder.symbol(RT_ARGV, rt_argv as *const u8);
    builder.symbol(RT_PARSE_INT, rt_parse_int as *const u8);
    builder.symbol(RT_CLOCK, rt_clock as *const u8);
    builder.symbol(RT_MEMO_LOOKUP, rt_memo_lookup as *const u8);
    builder.symbol(RT_MEMO_STORE, rt_memo_store as *const u8);
    builder.symbol(RT_SPECIALIZATION_HIT, rt_specialization_hit as *const u8);
    builder.symbol(
        RT_SPECIALIZATION_FALLBACK,
        rt_specialization_fallback as *const u8,
    );
    builder.symbol(
        RT_SPECIALIZATION_ENABLED,
        rt_specialization_enabled as *const u8,
    );
    builder.symbol(RT_FREE, rt_free as *const u8);
    builder.symbol(RT_STR_CONCAT, rt_str_concat as *const u8);
    builder.symbol(RT_INT_TO_STR, rt_int_to_str as *const u8);
    builder.symbol(RT_FLOAT_TO_STR, rt_float_to_str as *const u8);
    builder.symbol(RT_BOOL_TO_STR, rt_bool_to_str as *const u8);
    builder.symbol(RT_STR_LEN, rt_str_len as *const u8);
    builder.symbol(RT_ARRAY_ALLOC, rt_array_alloc as *const u8);
    builder.symbol(RT_ARRAY_LEN, rt_array_len as *const u8);
    builder.symbol(RT_BOUNDS_PANIC, rt_bounds_panic as *const u8);
    builder.symbol(RT_ARRAY_ENSURE_UNIQUE, rt_array_ensure_unique as *const u8);
    builder.symbol(RT_ARRAY_RETAIN, rt_array_retain as *const u8);
    builder.symbol(RT_ARRAY_GET, rt_array_get as *const u8);
    builder.symbol(RT_ARRAY_SET, rt_array_set as *const u8);
}

fn jit_value_to_exit_code(value: JitValue) -> Result<i32, String> {
    Ok(match value {
        JitValue::Unit => 0,
        JitValue::Bool(value) => i32::from(value),
        JitValue::Int(value) => value as i32,
        JitValue::UInt(value) => value as i32,
        JitValue::Float32(value) => value as i32,
        JitValue::Float64(value) => value as i32,
        JitValue::Pointer(value) => value as i32,
    })
}

unsafe fn call_zero_arg_function(
    function_ptr: *const u8,
    function_layout: FunctionLayout,
) -> Result<JitValue, String> {
    Ok(match function_layout.return_ty {
        JitType::Unit => {
            let func = unsafe { mem::transmute::<_, extern "C" fn()>(function_ptr) };
            func();
            JitValue::Unit
        }
        JitType::Float32 => {
            let func = unsafe { mem::transmute::<_, extern "C" fn() -> f32>(function_ptr) };
            JitValue::Float32(func())
        }
        JitType::Float64 => {
            let func = unsafe { mem::transmute::<_, extern "C" fn() -> f64>(function_ptr) };
            JitValue::Float64(func())
        }
        JitType::Str | JitType::OpaquePtr => {
            let func = unsafe { mem::transmute::<_, extern "C" fn() -> usize>(function_ptr) };
            JitValue::Pointer(func())
        }
        JitType::Bool => {
            let func = unsafe { mem::transmute::<_, extern "C" fn() -> u8>(function_ptr) };
            JitValue::Bool(func() != 0)
        }
        JitType::Int {
            bits: 8,
            signed: true,
        } => {
            let func = unsafe { mem::transmute::<_, extern "C" fn() -> i8>(function_ptr) };
            JitValue::Int(i128::from(func()))
        }
        JitType::Int {
            bits: 8,
            signed: false,
        } => {
            let func = unsafe { mem::transmute::<_, extern "C" fn() -> u8>(function_ptr) };
            JitValue::UInt(u128::from(func()))
        }
        JitType::Int {
            bits: 16,
            signed: true,
        } => {
            let func = unsafe { mem::transmute::<_, extern "C" fn() -> i16>(function_ptr) };
            JitValue::Int(i128::from(func()))
        }
        JitType::Int {
            bits: 16,
            signed: false,
        } => {
            let func = unsafe { mem::transmute::<_, extern "C" fn() -> u16>(function_ptr) };
            JitValue::UInt(u128::from(func()))
        }
        JitType::Int {
            bits: 32,
            signed: true,
        } => {
            let func = unsafe { mem::transmute::<_, extern "C" fn() -> i32>(function_ptr) };
            JitValue::Int(i128::from(func()))
        }
        JitType::Int {
            bits: 32,
            signed: false,
        } => {
            let func = unsafe { mem::transmute::<_, extern "C" fn() -> u32>(function_ptr) };
            JitValue::UInt(u128::from(func()))
        }
        JitType::Int {
            bits: 64,
            signed: true,
        } => {
            let func = unsafe { mem::transmute::<_, extern "C" fn() -> i64>(function_ptr) };
            JitValue::Int(i128::from(func()))
        }
        JitType::Int {
            bits: 64,
            signed: false,
        } => {
            let func = unsafe { mem::transmute::<_, extern "C" fn() -> u64>(function_ptr) };
            JitValue::UInt(u128::from(func()))
        }
        JitType::Int {
            bits: 128,
            signed: true,
        } => {
            let func = unsafe { mem::transmute::<_, extern "C" fn() -> i128>(function_ptr) };
            JitValue::Int(func())
        }
        JitType::Int {
            bits: 128,
            signed: false,
        } => {
            let func = unsafe { mem::transmute::<_, extern "C" fn() -> u128>(function_ptr) };
            JitValue::UInt(func())
        }
        JitType::Int { bits, .. } => {
            return Err(format!("unsupported JIT return width: {bits}"));
        }
    })
}

fn analyze_module(module: &MirModule) -> HashMap<String, FunctionLayout> {
    let mut return_types: HashMap<String, JitType> = module
        .functions
        .iter()
        .map(|func| {
            (
                func.name.clone(),
                infer_jit_type_from_type_id(func.return_ty).unwrap_or(JitType::Int {
                    bits: 32,
                    signed: true,
                }),
            )
        })
        .collect();

    let mut layouts: HashMap<String, FunctionLayout> = module
        .functions
        .iter()
        .map(|func| (func.name.clone(), analyze_function(func, &return_types)))
        .collect();

    let mut changed = false;
    for func in &module.functions {
        if let Some(layout) = layouts.get(&func.name) {
            for block in &func.blocks {
                if let Terminator::Return(ret_val) = &block.terminator {
                    let ret_ty = value_type(layout, *ret_val);
                    if ret_ty == JitType::OpaquePtr
                        && return_types.get(&func.name) != Some(&JitType::OpaquePtr)
                    {
                        return_types.insert(func.name.clone(), JitType::OpaquePtr);
                        changed = true;
                    }
                }
            }
        }
    }
    if changed {
        layouts = module
            .functions
            .iter()
            .map(|func| {
                let mut l = analyze_function(func, &return_types);
                if let Some(&rt) = return_types.get(&func.name)
                    && rt == JitType::OpaquePtr
                {
                    l.return_ty = JitType::OpaquePtr;
                }
                (func.name.clone(), l)
            })
            .collect();
    }
    layouts
}

pub fn analyze_call_cache(module: &MirModule, options: &JitOptions) -> CallCacheAnalysis {
    let layouts = analyze_module(module);
    build_call_cache_analysis(module, &layouts, options)
}

fn build_call_cache_analysis(
    module: &MirModule,
    layouts: &HashMap<String, FunctionLayout>,
    options: &JitOptions,
) -> CallCacheAnalysis {
    let semantic_reasons = agam_mir::analysis::semantic_call_cache_rejection_reasons(module);
    let support_reasons = module
        .functions
        .iter()
        .map(|function| {
            let mut reasons = semantic_reasons
                .get(&function.name)
                .cloned()
                .unwrap_or_default();
            reasons.extend(
                layouts
                    .get(&function.name)
                    .map(jit_call_cache_support_reasons)
                    .unwrap_or_else(|| {
                        vec![CallCacheRejectReason::UnsupportedReturnType {
                            description: "function layout analysis failed".into(),
                        }]
                    }),
            );
            (function.name.clone(), reasons)
        })
        .collect();
    agam_mir::analysis::analyze_call_cache(
        module,
        &call_cache_request_from_options(options),
        &support_reasons,
    )
}

fn call_cache_request_from_options(options: &JitOptions) -> CallCacheRequest {
    let mut include_only = options
        .call_cache_only
        .iter()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    include_only.extend(options.call_cache_optimize_only.iter().cloned());

    CallCacheRequest {
        enable_all: options.call_cache || options.call_cache_optimize,
        optimize_all: options.call_cache_optimize,
        include_only,
        optimize_only: options.call_cache_optimize_only.iter().cloned().collect(),
        exclude: options.call_cache_exclude.iter().cloned().collect(),
    }
}

fn call_cache_plan_from_analysis(analysis: &CallCacheAnalysis) -> CallCachePlan {
    let function_names: Vec<String> = analysis
        .functions
        .iter()
        .filter_map(|function| function.mode.map(|_| function.name.clone()))
        .collect();
    let function_modes = analysis
        .functions
        .iter()
        .filter_map(|function| match function.mode {
            Some(MirCallCacheMode::Basic) => Some(CallCacheMode::Basic),
            Some(MirCallCacheMode::Optimize) => Some(CallCacheMode::Optimize),
            None => None,
        })
        .collect();
    let function_slots = function_names
        .iter()
        .enumerate()
        .map(|(index, name)| (name.clone(), index as i32))
        .collect();

    CallCachePlan {
        function_slots,
        function_names,
        function_modes,
    }
}

fn build_specialization_registry(
    module: &MirModule,
    layouts: &HashMap<String, FunctionLayout>,
    plans: &[CallCacheSpecializationPlan],
) -> SpecializationRegistry {
    let function_names: HashSet<&str> = module
        .functions
        .iter()
        .map(|function| function.name.as_str())
        .collect();
    let mut by_function = HashMap::new();

    for plan in plans {
        if !function_names.contains(plan.name.as_str()) {
            continue;
        }
        let Some(layout) = layouts.get(&plan.name) else {
            continue;
        };

        let mut stable_values: BTreeMap<usize, StableScalarValueProfile> = BTreeMap::new();
        for value in &plan.stable_values {
            let Some(param_ty) = layout.params.get(value.index).copied() else {
                continue;
            };
            if !supports_call_cache_type(param_ty) {
                continue;
            }
            let replace = stable_values
                .get(&value.index)
                .map(|current| value.matches > current.matches)
                .unwrap_or(true);
            if replace {
                stable_values.insert(value.index, value.clone());
            }
        }

        if stable_values.is_empty() {
            continue;
        }

        let stable_values: Vec<_> = stable_values.into_values().collect();
        by_function
            .entry(plan.name.clone())
            .or_insert_with(Vec::new)
            .push(JitFunctionSpecialization {
                clone_name: specialization_clone_name(&plan.name, &stable_values),
                stable_values,
                feedback_index: 0,
            });
    }

    for specializations in by_function.values_mut() {
        specializations.sort_by(|left, right| {
            right
                .stable_values
                .len()
                .cmp(&left.stable_values.len())
                .then_with(|| {
                    right
                        .stable_values
                        .iter()
                        .map(|value| value.matches)
                        .sum::<u64>()
                        .cmp(
                            &left
                                .stable_values
                                .iter()
                                .map(|value| value.matches)
                                .sum::<u64>(),
                        )
                })
                .then_with(|| left.clone_name.cmp(&right.clone_name))
        });
        specializations.dedup_by(|left, right| left.stable_values == right.stable_values);
        for (index, specialization) in specializations.iter_mut().enumerate() {
            specialization.feedback_index = index;
        }
    }

    SpecializationRegistry { by_function }
}

fn specialization_clone_name(function: &str, stable_values: &[StableScalarValueProfile]) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    function.hash(&mut hasher);
    for value in stable_values {
        value.index.hash(&mut hasher);
        value.raw_bits.hash(&mut hasher);
    }
    format!(
        "__agam_spec_{}_{}",
        sanitize_symbol(function),
        hasher.finish()
    )
}

fn sanitize_symbol(name: &str) -> String {
    name.chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .collect()
}

fn jit_call_cache_support_reasons(layout: &FunctionLayout) -> Vec<CallCacheRejectReason> {
    let mut reasons = Vec::new();

    if layout.params.len() > MAX_CALL_CACHE_ARGS {
        reasons.push(CallCacheRejectReason::TooManyArguments {
            actual: layout.params.len(),
            max_supported: MAX_CALL_CACHE_ARGS,
        });
    }
    if !supports_call_cache_type(layout.return_ty) {
        reasons.push(CallCacheRejectReason::UnsupportedReturnType {
            description: describe_jit_call_cache_type(layout.return_ty),
        });
    }
    for (index, ty) in layout.params.iter().copied().enumerate() {
        if !supports_call_cache_type(ty) {
            reasons.push(CallCacheRejectReason::UnsupportedParameterType {
                index,
                description: describe_jit_call_cache_type(ty),
            });
        }
    }

    reasons
}

fn describe_jit_call_cache_type(ty: JitType) -> String {
    match ty {
        JitType::Unit => "unit results are not stored in the scalar runtime cache".into(),
        JitType::Str => {
            "strings are pointer-backed and do not have a stable scalar cache encoding yet".into()
        }
        JitType::OpaquePtr => {
            "pointer-like values carry unstable aliasing and identity for deterministic cache keys"
                .into()
        }
        JitType::Int { bits, .. } if bits > 64 => {
            format!("{bits}-bit integers are wider than the current 64-bit cache encoding")
        }
        _ => "the current runtime cache only supports scalar bool/int/float values".into(),
    }
}

fn analyze_function(func: &MirFunction, return_types: &HashMap<String, JitType>) -> FunctionLayout {
    let mut layout = FunctionLayout {
        params: func
            .params
            .iter()
            .map(|param| {
                infer_jit_type_from_type_id(param.ty).unwrap_or(JitType::Int {
                    bits: 64,
                    signed: false,
                })
            })
            .collect(),
        return_ty: infer_jit_type_from_type_id(func.return_ty).unwrap_or(JitType::Int {
            bits: 64,
            signed: false,
        }),
        value_types: HashMap::new(),
        local_types: HashMap::new(),
        value_struct_names: HashMap::new(),
        local_struct_names: HashMap::new(),
        enum_payload_slots: HashMap::new(),
        local_enum_payload_slots: HashMap::new(),
    };

    for (index, param) in func.params.iter().enumerate() {
        let ty = layout.params[index];
        layout.value_types.insert(param.value, ty);
        layout.local_types.insert(param.name.clone(), ty);
    }

    for block in &func.blocks {
        for instr in &block.instructions {
            let ty = match &instr.op {
                Op::ConstInt(_val) => {
                    infer_jit_type_from_type_id(instr.ty).unwrap_or(JitType::Int {
                        bits: 64,
                        signed: true,
                    })
                }
                Op::ConstFloat(_) => {
                    infer_jit_type_from_type_id(instr.ty).unwrap_or(JitType::Float64)
                }
                Op::ConstBool(_) => JitType::Bool,
                Op::ConstString(_) => JitType::Str,
                Op::Unit => JitType::Unit,
                Op::Copy(value) => {
                    if let Some(slots) = layout.enum_payload_slots.get(value).cloned() {
                        layout.enum_payload_slots.insert(instr.result, slots);
                    }
                    if let Some(sname) = layout.value_struct_names.get(value).cloned() {
                        layout.value_struct_names.insert(instr.result, sname);
                    }
                    value_type(&layout, *value)
                }
                Op::BinOp { op, left, right } => {
                    infer_binop_type(*op, value_type(&layout, *left), value_type(&layout, *right))
                }
                Op::UnOp { op, operand } => infer_unop_type(*op, value_type(&layout, *operand)),
                Op::Call { callee, .. } => {
                    if is_print_builtin(callee) {
                        infer_jit_type_from_type_id(instr.ty).unwrap_or(JitType::Unit)
                    } else if let Some(sig) = builtin_signature(callee) {
                        sig.return_ty
                    } else {
                        *return_types.get(callee).unwrap_or(&JitType::Int {
                            bits: 32,
                            signed: true,
                        })
                    }
                }
                Op::LoadLocal(name) => {
                    if let Some(sname) = layout.local_struct_names.get(name).cloned() {
                        layout.value_struct_names.insert(instr.result, sname);
                    }
                    if let Some(slots) = layout.local_enum_payload_slots.get(name).cloned() {
                        layout.enum_payload_slots.insert(instr.result, slots);
                        enum_pack_type()
                    } else {
                        layout
                            .local_types
                            .get(name)
                            .copied()
                            .or_else(|| infer_jit_type_from_type_id(instr.ty))
                            .unwrap_or(JitType::Int {
                                bits: 32,
                                signed: true,
                            })
                    }
                }
                Op::StoreLocal { name, value } => {
                    if let Some(sname) = layout.value_struct_names.get(value).cloned() {
                        layout.local_struct_names.insert(name.clone(), sname);
                    }
                    let ty = if let Some(slots) = layout.enum_payload_slots.get(value).cloned() {
                        layout.local_enum_payload_slots.insert(name.clone(), slots);
                        enum_pack_type()
                    } else if value_type(&layout, *value) == JitType::OpaquePtr {
                        layout.local_enum_payload_slots.remove(name);
                        JitType::OpaquePtr
                    } else {
                        layout.local_enum_payload_slots.remove(name);
                        layout
                            .local_types
                            .get(name)
                            .copied()
                            .or_else(|| infer_jit_type_from_type_id(instr.ty))
                            .unwrap_or_else(|| value_type(&layout, *value))
                    };
                    layout.local_types.insert(name.clone(), ty);
                    ty
                }
                Op::Alloca { name, ty } | Op::ArcAlloc { name, ty } => {
                    let ty = layout
                        .local_types
                        .get(name)
                        .copied()
                        .or_else(|| infer_jit_type_from_type_id(*ty))
                        .unwrap_or(JitType::Int {
                            bits: 32,
                            signed: true,
                        });
                    layout.local_types.insert(name.clone(), ty);
                    layout.local_struct_names.insert(name.clone(), name.clone());
                    layout.value_struct_names.insert(instr.result, name.clone());
                    JitType::Unit
                }
                Op::ArcRetain { value } => {
                    if let Some(slots) = layout.enum_payload_slots.get(value).cloned() {
                        layout.enum_payload_slots.insert(instr.result, slots);
                    }
                    value_type(&layout, *value)
                }
                Op::ArcRelease { .. } | Op::StackDrop { .. } | Op::BoundsCheck { .. } => {
                    JitType::Unit
                }
                Op::ArrayAlloc { .. } | Op::EnsureUnique { .. } => JitType::OpaquePtr,
                Op::ArrayLen { .. } => JitType::Int {
                    bits: 64,
                    signed: true,
                },
                Op::StoreIndex { value, .. } => value_type(&layout, *value),
                Op::GetField { .. } => {
                    infer_jit_type_from_type_id(instr.ty).unwrap_or(JitType::Int {
                        bits: 64,
                        signed: false,
                    })
                }
                Op::GetIndex { object, .. } => infer_jit_type_from_type_id(instr.ty)
                    .unwrap_or_else(|| value_type(&layout, *object)),
                Op::Phi(entries) => {
                    if let Some((_, v)) = entries
                        .iter()
                        .find(|(_, v)| layout.value_struct_names.contains_key(v))
                    {
                        if let Some(sname) = layout.value_struct_names.get(v).cloned() {
                            layout.value_struct_names.insert(instr.result, sname);
                        }
                    }
                    if let Some(slots) = merged_enum_payload_slots(&layout, entries) {
                        layout.enum_payload_slots.insert(instr.result, slots);
                    }
                    entries
                        .iter()
                        .map(|(_, value)| value_type(&layout, *value))
                        .reduce(merge_type)
                        .unwrap_or(JitType::Int {
                            bits: 32,
                            signed: true,
                        })
                }
                Op::Cast { target_ty, value } => infer_jit_type_from_type_id(*target_ty)
                    .unwrap_or_else(|| value_type(&layout, *value)),
                Op::EnumConstruct { payload, .. } => {
                    let slots = enum_payload_slots_from_values(&layout, payload);
                    layout.enum_payload_slots.insert(instr.result, slots);
                    enum_pack_type()
                }
                Op::EnumTag(_) => JitType::Int {
                    bits: 32,
                    signed: true,
                },
                Op::StructConstruct { name, fields } => {
                    layout.value_struct_names.insert(instr.result, name.clone());
                    let payload_ids: Vec<ValueId> = fields.iter().map(|(_, v)| *v).collect();
                    let slots = struct_payload_slots_from_values(&layout, &payload_ids);
                    layout.enum_payload_slots.insert(instr.result, slots);
                    JitType::Int {
                        bits: 64,
                        signed: false,
                    }
                }
                Op::EnumPayload { value, field_index } => layout
                    .enum_payload_slots
                    .get(value)
                    .and_then(|slots| slots.get(*field_index as usize).copied())
                    .map(|slot| slot.ty)
                    .or_else(|| infer_jit_type_from_type_id(instr.ty))
                    .unwrap_or(JitType::Int {
                        bits: 32,
                        signed: true,
                    }),
                Op::EffectPerform { .. }
                | Op::HandleWith { .. }
                | Op::GpuKernelLaunch { .. }
                | Op::GpuSharedAlloc { .. }
                | Op::GpuIntrinsic { .. }
                | Op::InlineAsm { .. }
                | Op::Syscall { .. } => JitType::Int {
                    bits: 64,
                    signed: true,
                },
            };
            layout.value_types.insert(instr.result, ty);
        }
    }

    let return_values: Vec<JitType> = func
        .blocks
        .iter()
        .filter_map(|block| match block.terminator {
            Terminator::Return(value) => Some(value_type(&layout, value)),
            _ => None,
        })
        .collect();
    if let Some(return_ty) = return_values.into_iter().reduce(merge_type) {
        layout.return_ty = return_ty;
    }

    layout
}

fn infer_jit_type_from_type_id(type_id: agam_sema::symbol::TypeId) -> Option<JitType> {
    match builtin_type_by_id(type_id)? {
        Type::Int(size) => Some(JitType::Int {
            bits: int_bits(size),
            signed: true,
        }),
        Type::UInt(size) => Some(JitType::Int {
            bits: int_bits(size),
            signed: false,
        }),
        Type::Float(FloatSize::F32) => Some(JitType::Float32),
        Type::Float(FloatSize::F64) => Some(JitType::Float64),
        Type::Bool => Some(JitType::Bool),
        Type::Char => Some(JitType::Int {
            bits: 32,
            signed: false,
        }),
        Type::Str => Some(JitType::Str),
        Type::Unit | Type::Never => Some(JitType::Unit),
        Type::Ref { .. } | Type::Ptr { .. } => Some(JitType::OpaquePtr),
        Type::Any
        | Type::Named(_)
        | Type::Function { .. }
        | Type::DynTrait(_)
        | Type::Generic { .. }
        | Type::Optional(_)
        | Type::Result { .. } => Some(JitType::Int {
            bits: 64,
            signed: false,
        }),
        _ => None,
    }
}

fn supports_call_cache_type(ty: JitType) -> bool {
    match ty {
        JitType::Int { bits, .. } => bits <= 64,
        JitType::Float32 | JitType::Float64 | JitType::Bool => true,
        JitType::Str | JitType::OpaquePtr | JitType::Unit => false,
    }
}

fn int_bits(size: IntSize) -> u16 {
    match size {
        IntSize::I8 => 8,
        IntSize::I16 => 16,
        IntSize::I32 => 32,
        IntSize::I64 | IntSize::ISize => 64,
        IntSize::I128 => 128,
        IntSize::I256 => 256,
        IntSize::I512 => 512,
    }
}

fn infer_binop_type(op: MirBinOp, left: JitType, right: JitType) -> JitType {
    match op {
        MirBinOp::Eq
        | MirBinOp::NotEq
        | MirBinOp::Lt
        | MirBinOp::LtEq
        | MirBinOp::Gt
        | MirBinOp::GtEq
        | MirBinOp::And
        | MirBinOp::Or => JitType::Bool,
        MirBinOp::Add if left == JitType::Str || right == JitType::Str => JitType::Str,
        _ if left == JitType::Float64 || right == JitType::Float64 => JitType::Float64,
        _ if left == JitType::Float32 || right == JitType::Float32 => JitType::Float32,
        _ => left,
    }
}

fn binop_operand_type(op: MirBinOp, left: JitType, right: JitType, result: JitType) -> JitType {
    match op {
        MirBinOp::Eq
        | MirBinOp::NotEq
        | MirBinOp::Lt
        | MirBinOp::LtEq
        | MirBinOp::Gt
        | MirBinOp::GtEq => merge_type(left, right),
        _ => result,
    }
}

fn infer_unop_type(op: MirUnOp, operand: JitType) -> JitType {
    match op {
        MirUnOp::Not => JitType::Bool,
        _ => operand,
    }
}

fn merge_type(left: JitType, right: JitType) -> JitType {
    if left == right {
        left
    } else if left == JitType::Float64 || right == JitType::Float64 {
        JitType::Float64
    } else if left == JitType::Float32 || right == JitType::Float32 {
        JitType::Float32
    } else if left.is_pointer_like() || right.is_pointer_like() {
        JitType::OpaquePtr
    } else if matches!(left, JitType::Int { .. } | JitType::Bool)
        && matches!(right, JitType::Int { .. } | JitType::Bool)
    {
        let (left_bits, left_signed) = left.int_spec().unwrap_or((32, true));
        let (right_bits, right_signed) = right.int_spec().unwrap_or((32, true));
        JitType::Int {
            bits: left_bits.max(right_bits),
            signed: left_signed || right_signed,
        }
    } else {
        left
    }
}

fn enum_pack_type() -> JitType {
    JitType::Int {
        bits: ENUM_PACK_BITS,
        signed: false,
    }
}

fn enum_payload_slots_from_values(
    layout: &FunctionLayout,
    payload: &[ValueId],
) -> Vec<EnumPayloadSlot> {
    let mut offset_bits = ENUM_TAG_BITS;
    payload
        .iter()
        .map(|value| {
            let ty = value_type(layout, *value);
            let width_bits = enum_payload_slot_width(ty);
            let slot = EnumPayloadSlot {
                offset_bits,
                width_bits,
                ty,
            };
            offset_bits = offset_bits.saturating_add(width_bits);
            slot
        })
        .collect()
}

fn struct_payload_slots_from_values(
    layout: &FunctionLayout,
    payload: &[ValueId],
) -> Vec<EnumPayloadSlot> {
    let mut offset_bits = 0;
    payload
        .iter()
        .map(|value| {
            let ty = value_type(layout, *value);
            let width_bits = enum_payload_slot_width(ty);
            let slot = EnumPayloadSlot {
                offset_bits,
                width_bits,
                ty,
            };
            offset_bits = offset_bits.saturating_add(width_bits);
            slot
        })
        .collect()
}

fn merged_enum_payload_slots(
    layout: &FunctionLayout,
    entries: &[(BlockId, ValueId)],
) -> Option<Vec<EnumPayloadSlot>> {
    let mut iter = entries
        .iter()
        .filter_map(|(_, value)| layout.enum_payload_slots.get(value));
    let first = iter.next()?.clone();
    if iter.all(|slots| slots == &first) {
        Some(first)
    } else {
        None
    }
}

fn enum_payload_slot_width(ty: JitType) -> u16 {
    let bits = match ty {
        JitType::Int { bits, .. } => bits,
        JitType::Bool => 8,
        JitType::Float32 => 32,
        JitType::Float64 => 64,
        JitType::Str | JitType::OpaquePtr => 64,
        JitType::Unit => 0,
    };
    if bits == 0 {
        0
    } else {
        bits.clamp(32, ENUM_PACK_BITS)
    }
}

fn emit_binop(
    builder: &mut FunctionBuilder<'_>,
    op: MirBinOp,
    left: Value,
    right: Value,
    left_ty: JitType,
    right_ty: JitType,
    result_ty: JitType,
) -> Result<Value, String> {
    Ok(match op {
        MirBinOp::Add => {
            if result_ty.is_float() {
                builder.ins().fadd(left, right)
            } else {
                builder.ins().iadd(left, right)
            }
        }
        MirBinOp::Sub => {
            if result_ty.is_float() {
                builder.ins().fsub(left, right)
            } else {
                builder.ins().isub(left, right)
            }
        }
        MirBinOp::Mul => {
            if result_ty.is_float() {
                builder.ins().fmul(left, right)
            } else {
                builder.ins().imul(left, right)
            }
        }
        MirBinOp::Div => {
            if result_ty.is_float() {
                builder.ins().fdiv(left, right)
            } else if result_ty
                .int_spec()
                .map(|(_, signed)| signed)
                .unwrap_or(true)
            {
                builder.ins().sdiv(left, right)
            } else {
                builder.ins().udiv(left, right)
            }
        }
        MirBinOp::Mod => {
            if result_ty.is_float() {
                return Err(
                    "floating-point modulo is not yet supported by the Cranelift JIT slice".into(),
                );
            } else if result_ty
                .int_spec()
                .map(|(_, signed)| signed)
                .unwrap_or(true)
            {
                builder.ins().srem(left, right)
            } else {
                builder.ins().urem(left, right)
            }
        }
        MirBinOp::Eq
        | MirBinOp::NotEq
        | MirBinOp::Lt
        | MirBinOp::LtEq
        | MirBinOp::Gt
        | MirBinOp::GtEq => {
            let cond = if left_ty.is_float() || right_ty.is_float() {
                let cc = match op {
                    MirBinOp::Eq => FloatCC::Equal,
                    MirBinOp::NotEq => FloatCC::NotEqual,
                    MirBinOp::Lt => FloatCC::LessThan,
                    MirBinOp::LtEq => FloatCC::LessThanOrEqual,
                    MirBinOp::Gt => FloatCC::GreaterThan,
                    MirBinOp::GtEq => FloatCC::GreaterThanOrEqual,
                    _ => unreachable!(),
                };
                builder.ins().fcmp(cc, left, right)
            } else {
                let cc = match op {
                    MirBinOp::Eq => IntCC::Equal,
                    MirBinOp::NotEq => IntCC::NotEqual,
                    MirBinOp::Lt => {
                        if left_ty
                            .int_spec()
                            .map(|(_, signed)| signed)
                            .unwrap_or(false)
                        {
                            IntCC::SignedLessThan
                        } else {
                            IntCC::UnsignedLessThan
                        }
                    }
                    MirBinOp::LtEq => {
                        if left_ty
                            .int_spec()
                            .map(|(_, signed)| signed)
                            .unwrap_or(false)
                        {
                            IntCC::SignedLessThanOrEqual
                        } else {
                            IntCC::UnsignedLessThanOrEqual
                        }
                    }
                    MirBinOp::Gt => {
                        if left_ty
                            .int_spec()
                            .map(|(_, signed)| signed)
                            .unwrap_or(false)
                        {
                            IntCC::SignedGreaterThan
                        } else {
                            IntCC::UnsignedGreaterThan
                        }
                    }
                    MirBinOp::GtEq => {
                        if left_ty
                            .int_spec()
                            .map(|(_, signed)| signed)
                            .unwrap_or(false)
                        {
                            IntCC::SignedGreaterThanOrEqual
                        } else {
                            IntCC::UnsignedGreaterThanOrEqual
                        }
                    }
                    _ => unreachable!(),
                };
                builder.ins().icmp(cc, left, right)
            };
            let one = builder.ins().iconst(types::I8, 1);
            let zero = builder.ins().iconst(types::I8, 0);
            builder.ins().select(cond, one, zero)
        }
        MirBinOp::And => builder.ins().band(left, right),
        MirBinOp::Or => builder.ins().bor(left, right),
        MirBinOp::BitAnd => builder.ins().band(left, right),
        MirBinOp::BitOr => builder.ins().bor(left, right),
        MirBinOp::BitXor => builder.ins().bxor(left, right),
        MirBinOp::Shl => builder.ins().ishl(left, right),
        MirBinOp::Shr => {
            if result_ty
                .int_spec()
                .map(|(_, signed)| signed)
                .unwrap_or(false)
            {
                builder.ins().sshr(left, right)
            } else {
                builder.ins().ushr(left, right)
            }
        }
    })
}

fn emit_unop(
    builder: &mut FunctionBuilder<'_>,
    op: MirUnOp,
    operand: Value,
    operand_ty: JitType,
    result_ty: JitType,
) -> Result<Value, String> {
    Ok(match op {
        MirUnOp::Neg => {
            if operand_ty.is_float() {
                builder.ins().fneg(operand)
            } else {
                let zero = builder.ins().iconst(operand_ty.clif_type(types::I64), 0);
                builder.ins().isub(zero, operand)
            }
        }
        MirUnOp::Not => {
            if result_ty == JitType::Bool {
                let is_zero = builder.ins().icmp_imm(IntCC::Equal, operand, 0);
                let one = builder.ins().iconst(types::I8, 1);
                let zero = builder.ins().iconst(types::I8, 0);
                builder.ins().select(is_zero, one, zero)
            } else {
                builder.ins().bnot(operand)
            }
        }
        MirUnOp::BitNot => builder.ins().bnot(operand),
    })
}

fn emit_enum_construct(
    builder: &mut FunctionBuilder<'_>,
    layout: &FunctionLayout,
    values: &HashMap<ValueId, Value>,
    result: ValueId,
    tag: u32,
    payload: &[ValueId],
    mem_flags: cranelift_codegen::ir::MemFlags,
    pointer_type: ClifType,
) -> Result<Value, String> {
    let mut packed = builder.ins().iconst(types::I64, i64::from(tag));
    let fallback_slots = enum_payload_slots_from_values(layout, payload);
    let slots = layout
        .enum_payload_slots
        .get(&result)
        .map(Vec::as_slice)
        .unwrap_or(fallback_slots.as_slice());

    for (index, payload_id) in payload.iter().enumerate() {
        let Some(slot) = slots.get(index).copied() else {
            continue;
        };
        if slot.width_bits == 0 {
            continue;
        }
        if slot.offset_bits.saturating_add(slot.width_bits) > ENUM_PACK_BITS {
            return Err(format!(
                "enum payload field {index} exceeds the current 64-bit JIT enum representation"
            ));
        }

        let payload_value = lookup_value(values, *payload_id)?;
        let payload_ty = value_type(layout, *payload_id);
        let bits = enum_payload_value_to_bits(
            builder,
            payload_value,
            payload_ty,
            slot.width_bits,
            mem_flags,
            pointer_type,
        )?;
        let shifted = if slot.offset_bits == 0 {
            bits
        } else {
            builder.ins().ishl_imm(bits, i64::from(slot.offset_bits))
        };
        packed = builder.ins().bor(packed, shifted);
    }

    Ok(packed)
}

fn emit_struct_construct(
    builder: &mut FunctionBuilder<'_>,
    layout: &FunctionLayout,
    values: &HashMap<ValueId, Value>,
    result: ValueId,
    payload: &[ValueId],
    mem_flags: cranelift_codegen::ir::MemFlags,
    pointer_type: ClifType,
) -> Result<Value, String> {
    let mut packed = builder.ins().iconst(types::I64, 0);
    let fallback_slots = struct_payload_slots_from_values(layout, payload);
    let slots = layout
        .enum_payload_slots
        .get(&result)
        .map(Vec::as_slice)
        .unwrap_or(fallback_slots.as_slice());

    for (index, payload_id) in payload.iter().enumerate() {
        let Some(slot) = slots.get(index).copied() else {
            continue;
        };
        if slot.width_bits == 0 {
            continue;
        }
        if slot.offset_bits.saturating_add(slot.width_bits) > ENUM_PACK_BITS {
            return Err(format!(
                "struct field {index} exceeds the current 64-bit JIT struct representation"
            ));
        }

        let payload_value = lookup_value(values, *payload_id)?;
        let payload_ty = value_type(layout, *payload_id);
        let bits = enum_payload_value_to_bits(
            builder,
            payload_value,
            payload_ty,
            slot.width_bits,
            mem_flags,
            pointer_type,
        )?;
        let shifted = if slot.offset_bits == 0 {
            bits
        } else {
            builder.ins().ishl_imm(bits, i64::from(slot.offset_bits))
        };
        packed = builder.ins().bor(packed, shifted);
    }

    Ok(packed)
}

fn emit_enum_payload(
    builder: &mut FunctionBuilder<'_>,
    layout: &FunctionLayout,
    values: &HashMap<ValueId, Value>,
    result: ValueId,
    value: ValueId,
    field_index: u32,
    mem_flags: cranelift_codegen::ir::MemFlags,
    pointer_type: ClifType,
) -> Result<Value, String> {
    let result_ty = value_type(layout, result);
    let fallback_slot = EnumPayloadSlot {
        offset_bits: ENUM_TAG_BITS + (field_index as u16).saturating_mul(32),
        width_bits: enum_payload_slot_width(result_ty),
        ty: result_ty,
    };
    let slot = layout
        .enum_payload_slots
        .get(&value)
        .and_then(|slots| slots.get(field_index as usize).copied())
        .unwrap_or(fallback_slot);
    if slot.width_bits == 0 {
        return Ok(default_value(builder, result_ty, pointer_type));
    }
    if slot.offset_bits.saturating_add(slot.width_bits) > ENUM_PACK_BITS {
        return Err(format!(
            "enum payload field {field_index} exceeds the current 64-bit JIT enum representation"
        ));
    }

    let packed = enum_value_as_pack(
        builder,
        lookup_value(values, value)?,
        value_type(layout, value),
        pointer_type,
    )?;
    let shifted = if slot.offset_bits == 0 {
        packed
    } else {
        builder.ins().ushr_imm(packed, i64::from(slot.offset_bits))
    };
    let bits = mask_low_bits(builder, shifted, slot.width_bits);
    enum_bits_to_payload_value(builder, bits, result_ty, mem_flags, pointer_type)
}

fn enum_payload_value_to_bits(
    builder: &mut FunctionBuilder<'_>,
    value: Value,
    ty: JitType,
    width_bits: u16,
    mem_flags: cranelift_codegen::ir::MemFlags,
    pointer_type: ClifType,
) -> Result<Value, String> {
    let raw = match ty {
        JitType::Float32 => {
            let bits = builder.ins().bitcast(types::I32, mem_flags, value);
            builder.ins().uextend(types::I64, bits)
        }
        JitType::Float64 => builder.ins().bitcast(types::I64, mem_flags, value),
        JitType::Str | JitType::OpaquePtr => {
            let pointer_bits = pointer_type.bits() as u16;
            normalize_int(
                builder,
                value,
                JitType::Int {
                    bits: pointer_bits,
                    signed: false,
                },
                ENUM_PACK_BITS,
                false,
            )
        }
        JitType::Unit => builder.ins().iconst(types::I64, 0),
        JitType::Bool | JitType::Int { .. } => {
            normalize_int(builder, value, ty, ENUM_PACK_BITS, false)
        }
    };
    Ok(mask_low_bits(builder, raw, width_bits))
}

fn enum_bits_to_payload_value(
    builder: &mut FunctionBuilder<'_>,
    bits: Value,
    ty: JitType,
    mem_flags: cranelift_codegen::ir::MemFlags,
    pointer_type: ClifType,
) -> Result<Value, String> {
    Ok(match ty {
        JitType::Float32 => {
            let raw = builder.ins().ireduce(types::I32, bits);
            builder.ins().bitcast(types::F32, mem_flags, raw)
        }
        JitType::Float64 => {
            let raw = builder.ins().ireduce(types::I64, bits);
            builder.ins().bitcast(types::F64, mem_flags, raw)
        }
        JitType::Str | JitType::OpaquePtr => {
            let pointer_bits = pointer_type.bits() as u16;
            normalize_int(
                builder,
                bits,
                JitType::Int {
                    bits: ENUM_PACK_BITS,
                    signed: false,
                },
                pointer_bits,
                false,
            )
        }
        JitType::Unit => default_value(builder, ty, pointer_type),
        JitType::Bool | JitType::Int { .. } => {
            let (target_bits, signed) = ty.int_spec().unwrap_or((32, true));
            normalize_int(
                builder,
                bits,
                JitType::Int {
                    bits: ENUM_PACK_BITS,
                    signed: false,
                },
                target_bits,
                signed,
            )
        }
    })
}

fn enum_value_as_pack(
    builder: &mut FunctionBuilder<'_>,
    value: Value,
    ty: JitType,
    pointer_type: ClifType,
) -> Result<Value, String> {
    Ok(match ty {
        JitType::Int {
            bits: ENUM_PACK_BITS,
            ..
        } => value,
        JitType::Bool | JitType::Unit | JitType::Int { .. } => {
            normalize_int(builder, value, ty, ENUM_PACK_BITS, false)
        }
        JitType::Str | JitType::OpaquePtr => {
            let pointer_bits = pointer_type.bits() as u16;
            normalize_int(
                builder,
                value,
                JitType::Int {
                    bits: pointer_bits,
                    signed: false,
                },
                ENUM_PACK_BITS,
                false,
            )
        }
        JitType::Float32 | JitType::Float64 => {
            return Err("floating-point values cannot be decoded as JIT enum packs".into());
        }
    })
}

fn mask_low_bits(builder: &mut FunctionBuilder<'_>, value: Value, width_bits: u16) -> Value {
    if width_bits >= ENUM_PACK_BITS {
        value
    } else if width_bits == 0 {
        builder.ins().iconst(types::I64, 0)
    } else {
        let shift = i64::from(ENUM_PACK_BITS - width_bits);
        let shifted = builder.ins().ishl_imm(value, shift);
        builder.ins().ushr_imm(shifted, shift)
    }
}

fn emit_cast(
    builder: &mut FunctionBuilder<'_>,
    value: Value,
    source_ty: JitType,
    target_ty: JitType,
    mem_flags: cranelift_codegen::ir::MemFlags,
    pointer_type: ClifType,
) -> Result<Value, String> {
    if source_ty == target_ty {
        return Ok(value);
    }

    Ok(match (source_ty, target_ty) {
        (JitType::Float32, JitType::Float64) => builder.ins().fpromote(types::F64, value),
        (JitType::Float64, JitType::Float32) => builder.ins().fdemote(types::F32, value),
        (source, target)
            if source.is_float() && matches!(target, JitType::Int { .. } | JitType::Bool) =>
        {
            let int_type = target.clif_type(pointer_type);
            if target.int_spec().map(|(_, signed)| signed).unwrap_or(false) {
                builder.ins().fcvt_to_sint_sat(int_type, value)
            } else {
                builder.ins().fcvt_to_uint_sat(int_type, value)
            }
        }
        (source, target)
            if matches!(source, JitType::Int { .. } | JitType::Bool) && target.is_float() =>
        {
            let (_, signed) = source.int_spec().unwrap_or((8, false));
            let normalized = normalize_int(builder, value, source, 64, signed);
            let float_type = target.clif_type(pointer_type);
            if signed {
                builder.ins().fcvt_from_sint(float_type, normalized)
            } else {
                builder.ins().fcvt_from_uint(float_type, normalized)
            }
        }
        (source, target)
            if matches!(source, JitType::Int { .. } | JitType::Bool)
                && matches!(target, JitType::Int { .. } | JitType::Bool) =>
        {
            let (bits, signed) = target.int_spec().unwrap_or((8, false));
            normalize_int(builder, value, source, bits, signed)
        }
        (JitType::Str, JitType::OpaquePtr)
        | (JitType::OpaquePtr, JitType::Str)
        | (JitType::Str, JitType::Str)
        | (JitType::OpaquePtr, JitType::OpaquePtr) => value,
        (JitType::Str, JitType::Int { .. })
        | (JitType::OpaquePtr, JitType::Int { .. })
        | (JitType::Str, JitType::Bool)
        | (JitType::OpaquePtr, JitType::Bool)
        | (JitType::Int { .. }, JitType::Str)
        | (JitType::Int { .. }, JitType::OpaquePtr)
        | (JitType::Bool, JitType::Str)
        | (JitType::Bool, JitType::OpaquePtr) => {
            builder
                .ins()
                .bitcast(target_ty.clif_type(pointer_type), mem_flags, value)
        }
        (_, JitType::Unit) => default_value(builder, JitType::Unit, pointer_type),
        (JitType::Unit, target) => default_value(builder, target, pointer_type),
        _ => {
            return Err(format!(
                "unsupported JIT cast from {source_ty:?} to {target_ty:?}"
            ));
        }
    })
}

fn value_to_call_cache_bits(
    builder: &mut FunctionBuilder<'_>,
    value: Value,
    ty: JitType,
    mem_flags: cranelift_codegen::ir::MemFlags,
) -> Result<Value, String> {
    Ok(match ty {
        JitType::Int { signed, .. } => normalize_int(builder, value, ty, 64, signed),
        JitType::Bool => normalize_int(builder, value, JitType::Bool, 64, false),
        JitType::Float64 => builder.ins().bitcast(types::I64, mem_flags, value),
        JitType::Float32 => {
            let raw = builder.ins().bitcast(types::I32, mem_flags, value);
            builder.ins().uextend(types::I64, raw)
        }
        _ => return Err(format!("unsupported JIT call-cache value type {ty:?}")),
    })
}

fn constant_value_from_call_cache_bits(
    builder: &mut FunctionBuilder<'_>,
    ty: JitType,
    raw_bits: u64,
    mem_flags: cranelift_codegen::ir::MemFlags,
) -> Result<Value, String> {
    let bits = builder.ins().iconst(types::I64, raw_bits as i64);
    call_cache_bits_to_value(builder, bits, ty, mem_flags)
}

fn call_cache_bits_to_value(
    builder: &mut FunctionBuilder<'_>,
    bits: Value,
    ty: JitType,
    mem_flags: cranelift_codegen::ir::MemFlags,
) -> Result<Value, String> {
    Ok(match ty {
        JitType::Int {
            bits: target_bits,
            signed,
        } => normalize_int(
            builder,
            bits,
            JitType::Int { bits: 64, signed },
            target_bits,
            signed,
        ),
        JitType::Bool => normalize_int(
            builder,
            bits,
            JitType::Int {
                bits: 64,
                signed: false,
            },
            8,
            false,
        ),
        JitType::Float64 => builder.ins().bitcast(types::F64, mem_flags, bits),
        JitType::Float32 => {
            let raw = builder.ins().ireduce(types::I32, bits);
            builder.ins().bitcast(types::F32, mem_flags, raw)
        }
        _ => return Err(format!("unsupported JIT call-cache value type {ty:?}")),
    })
}

fn normalize_int(
    builder: &mut FunctionBuilder<'_>,
    value: Value,
    source_ty: JitType,
    target_bits: u16,
    target_signed: bool,
) -> Value {
    let (_, source_signed) = source_ty.int_spec().unwrap_or((8, false));
    let current_type = builder.func.dfg.value_type(value);
    let current_bits = current_type.bits() as u16;
    let target = match target_bits {
        8 => types::I8,
        16 => types::I16,
        32 => types::I32,
        64 => types::I64,
        128 => types::I128,
        _ => panic!("JIT backend cannot normalize {target_bits}-bit integers"),
    };

    if current_bits == target_bits {
        value
    } else if current_bits > target_bits {
        builder.ins().ireduce(target, value)
    } else if source_signed || target_signed {
        builder.ins().sextend(target, value)
    } else {
        builder.ins().uextend(target, value)
    }
}

fn default_value(builder: &mut FunctionBuilder<'_>, ty: JitType, pointer_type: ClifType) -> Value {
    match ty {
        JitType::Float32 => builder.ins().f32const(Ieee32::with_float(0.0)),
        JitType::Float64 => builder.ins().f64const(Ieee64::with_float(0.0)),
        JitType::Str | JitType::OpaquePtr => builder.ins().iconst(pointer_type, 0),
        _ => builder.ins().iconst(ty.clif_type(pointer_type), 0),
    }
}

fn predecessor_counts(function: &MirFunction) -> HashMap<BlockId, usize> {
    let mut counts = HashMap::new();
    for block in &function.blocks {
        match &block.terminator {
            Terminator::Jump(target) => {
                *counts.entry(*target).or_insert(0) += 1;
            }
            Terminator::Branch {
                then_block,
                else_block,
                ..
            } => {
                *counts.entry(*then_block).or_insert(0) += 1;
                *counts.entry(*else_block).or_insert(0) += 1;
            }
            Terminator::Switch { default, cases, .. } => {
                *counts.entry(*default).or_insert(0) += 1;
                for (_, target) in cases {
                    *counts.entry(*target).or_insert(0) += 1;
                }
            }
            Terminator::Return(_) | Terminator::ReturnVoid | Terminator::Unreachable => {}
        }
    }
    counts
}

fn note_predecessor(
    builder: &mut FunctionBuilder<'_>,
    block_id: BlockId,
    block: cranelift_codegen::ir::Block,
    seen_predecessors: &mut HashMap<BlockId, usize>,
    predecessor_totals: &HashMap<BlockId, usize>,
) {
    let seen = seen_predecessors.entry(block_id).or_insert(0);
    *seen += 1;
    if predecessor_totals.get(&block_id).copied() == Some(*seen) {
        builder.seal_block(block);
    }
}

fn value_type(layout: &FunctionLayout, value: ValueId) -> JitType {
    layout
        .value_types
        .get(&value)
        .copied()
        .unwrap_or(JitType::Int {
            bits: 64,
            signed: true,
        })
}

fn lookup_value(values: &HashMap<ValueId, Value>, id: ValueId) -> Result<Value, String> {
    values
        .get(&id)
        .copied()
        .ok_or_else(|| format!("missing JIT SSA value __v{}", id.0))
}

fn is_print_builtin(name: &str) -> bool {
    matches!(name, "print" | "println" | "print_int" | "print_str")
}

fn builtin_signature(name: &str) -> Option<BuiltinSig> {
    match name {
        "argc" => Some(BuiltinSig {
            return_ty: JitType::Int {
                bits: 32,
                signed: true,
            },
        }),
        "argv" => Some(BuiltinSig {
            return_ty: JitType::Str,
        }),
        "parse_int" => Some(BuiltinSig {
            return_ty: JitType::Int {
                bits: 32,
                signed: true,
            },
        }),
        "clock" => Some(BuiltinSig {
            return_ty: JitType::Float64,
        }),
        _ => None,
    }
}

fn builtin_arg_types(name: &str) -> Option<Vec<JitType>> {
    match name {
        "argc" | "clock" => Some(Vec::new()),
        "argv" => Some(vec![JitType::Int {
            bits: 32,
            signed: true,
        }]),
        "parse_int" => Some(vec![JitType::Str]),
        _ => None,
    }
}

fn with_runtime_args<T>(args: &[String], f: impl FnOnce() -> T) -> T {
    JIT_RUNTIME_ARGS.with(|cell| {
        let mut state = RuntimeArgs::default();
        state.storage = args
            .iter()
            .map(|arg| {
                CString::new(arg.as_bytes())
                    .unwrap_or_else(|_| CString::new(arg.replace('\0', "")).expect("valid arg"))
            })
            .collect();
        state.argv = state.storage.iter().map(|value| value.as_ptr()).collect();
        let previous = cell.replace(state);
        let result = f();
        let _ = cell.replace(previous);
        result
    })
}

fn with_captured_output<T>(f: impl FnOnce() -> T) -> (T, String) {
    JIT_OUTPUT_CAPTURE.with(|cell| {
        let previous = cell.replace(Some(String::new()));
        let result = f();
        let captured = cell.replace(previous).unwrap_or_default();
        (result, captured)
    })
}

fn with_call_cache<T>(
    plan: &CallCachePlan,
    specializations: &SpecializationRegistry,
    options: &JitOptions,
    f: impl FnOnce() -> T,
) -> T {
    if !options.call_cache
        && !options.call_cache_optimize
        && options.call_cache_only.is_empty()
        && options.call_cache_optimize_only.is_empty()
    {
        JIT_CALL_CACHE.with(|cell| {
            let mut state = cell.borrow_mut();
            state.active = None;
            state.last_run = None;
        });
        return f();
    }

    JIT_CALL_CACHE.with(|cell| {
        let mut state = cell.borrow_mut();
        state.active = Some(CallCacheRuntime::new(
            &plan.function_names,
            &plan.function_modes,
            specializations,
            options.call_cache_capacity,
            options.call_cache_warmup,
        ));
        state.last_run = None;
    });

    let result = f();

    JIT_CALL_CACHE.with(|cell| {
        let mut state = cell.borrow_mut();
        state.last_run = state.active.take().map(CallCacheRuntime::into_stats);
    });

    result
}

pub fn take_last_call_cache_stats() -> Option<JitCallCacheStats> {
    JIT_CALL_CACHE.with(|cell| cell.borrow_mut().last_run.take())
}

impl CallCacheRuntime {
    fn new(
        function_names: &[String],
        function_modes: &[CallCacheMode],
        specializations: &SpecializationRegistry,
        capacity: usize,
        warmup: u64,
    ) -> Self {
        Self {
            warmup,
            capacity,
            optimized_entries: 0,
            tick: 0,
            functions: function_names
                .iter()
                .enumerate()
                .map(|(index, name)| CallCacheFunctionState {
                    name: name.clone(),
                    mode: function_modes
                        .get(index)
                        .copied()
                        .unwrap_or(CallCacheMode::Basic),
                    calls: 0,
                    hits: 0,
                    stores: 0,
                    entries: HashMap::new(),
                    pending_candidates: [None; MAX_PENDING_CALL_CACHE_CANDIDATES],
                    observed_keys: HashMap::new(),
                    arg_profiles: (0..MAX_CALL_CACHE_ARGS)
                        .map(|_| ScalarArgumentProfile::default())
                        .collect(),
                    reuse_distance_total: 0,
                    reuse_distance_samples: 0,
                    max_reuse_distance: 0,
                    hottest_key: None,
                    specialization_feedback: specializations
                        .by_function
                        .get(name)
                        .map(|entries| {
                            entries
                                .iter()
                                .map(|specialization| SpecializationFeedbackState {
                                    stable_values: specialization.stable_values.clone(),
                                    ..Default::default()
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                    specialization_guard_hits: 0,
                    specialization_guard_fallbacks: 0,
                })
                .collect(),
        }
    }

    fn lookup(&mut self, slot: i32, key: CallCacheKey) -> Option<u64> {
        let function = self.functions.get_mut(slot as usize)?;
        function.calls += 1;
        self.tick = self.tick.saturating_add(1);
        function.observe_call(key, self.tick);
        if function.calls <= self.warmup {
            return None;
        }
        let value = {
            let entry = function.entries.get_mut(&key)?;
            entry.hits = entry.hits.saturating_add(1);
            entry.last_touch = self.tick;
            entry.payoff_score = entry.payoff_score.saturating_add(4);
            entry.value
        };
        function.hits += 1;
        function.remove_pending_candidate(&key);
        Some(value)
    }

    fn store(&mut self, slot: i32, key: CallCacheKey, value: u64) {
        let function_index = slot as usize;
        let Some(mode) = self
            .functions
            .get(function_index)
            .map(|function| function.mode)
        else {
            return;
        };
        if self
            .functions
            .get(function_index)
            .map(|function| function.calls <= self.warmup)
            .unwrap_or(true)
        {
            return;
        }
        match mode {
            CallCacheMode::Basic => {
                let decision = {
                    let function = &self.functions[function_index];
                    let observation = function.observation_for_key(&key, self.capacity);
                    agam_profile::adaptive_admission_decision_with_specialization_feedback(
                        &observation,
                        function.specialization_feedback_counts(),
                    )
                };
                let function = &mut self.functions[function_index];
                if !decision.admit {
                    return;
                }
                if !function.entries.contains_key(&key) && function.entries.len() >= self.capacity {
                    return;
                }
                function.entries.insert(
                    key,
                    CallCacheEntry {
                        value,
                        hits: 1,
                        last_touch: self.tick,
                        payoff_score: decision.payoff_score,
                    },
                );
                function.stores += 1;
            }
            CallCacheMode::Optimize => {
                let candidate_hits = {
                    let function = &mut self.functions[function_index];
                    function.record_pending_candidate(key, self.tick)
                };
                if candidate_hits < OPTIMIZED_CALL_CACHE_MIN_REPEATS as u32 {
                    return;
                }
                {
                    let function = &mut self.functions[function_index];
                    if let Some(entry) = function.entries.get_mut(&key) {
                        entry.value = value;
                        entry.last_touch = self.tick;
                        entry.hits = entry.hits.saturating_add(1);
                        entry.payoff_score = entry.payoff_score.saturating_add(4);
                        function.remove_pending_candidate(&key);
                        return;
                    }
                }
                let decision = {
                    let function = &self.functions[function_index];
                    let observation = function.observation_for_key(&key, self.capacity);
                    agam_profile::adaptive_admission_decision_with_specialization_feedback(
                        &observation,
                        function.specialization_feedback_counts(),
                    )
                };
                if !decision.admit {
                    return;
                }
                if self.optimized_entries < self.capacity {
                    let function = &mut self.functions[function_index];
                    function.entries.insert(
                        key,
                        CallCacheEntry {
                            value,
                            hits: candidate_hits,
                            last_touch: self.tick,
                            payoff_score: decision.payoff_score,
                        },
                    );
                    function.remove_pending_candidate(&key);
                    function.stores += 1;
                    self.optimized_entries += 1;
                    return;
                }

                let Some(victim) = self.global_optimized_victim() else {
                    return;
                };
                let victim_score = self.optimized_entry_score(victim.function_index, &victim.key);
                let candidate_score = (decision.payoff_score, self.tick);
                if candidate_score <= victim_score {
                    return;
                }
                if let Some(victim_function) = self.functions.get_mut(victim.function_index) {
                    victim_function.entries.remove(&victim.key);
                }
                let function = &mut self.functions[function_index];
                function.entries.insert(
                    key,
                    CallCacheEntry {
                        value,
                        hits: candidate_hits,
                        last_touch: self.tick,
                        payoff_score: decision.payoff_score,
                    },
                );
                function.remove_pending_candidate(&key);
                function.stores += 1;
            }
        }
    }

    fn record_specialization_hit(&mut self, slot: i32, specialization: i32) {
        if let Some(function) = self.functions.get_mut(slot as usize) {
            function.specialization_guard_hits =
                function.specialization_guard_hits.saturating_add(1);
            if let Some(feedback) = function
                .specialization_feedback
                .get_mut(specialization as usize)
            {
                feedback.hits = feedback.hits.saturating_add(1);
            }
        }
    }

    fn record_specialization_fallback(&mut self, slot: i32, specialization: i32) {
        if let Some(function) = self.functions.get_mut(slot as usize) {
            function.specialization_guard_fallbacks =
                function.specialization_guard_fallbacks.saturating_add(1);
            if let Some(feedback) = function
                .specialization_feedback
                .get_mut(specialization as usize)
            {
                feedback.fallbacks = feedback.fallbacks.saturating_add(1);
            }
        }
    }

    fn specialization_guard_enabled(&self, slot: i32, specialization: i32) -> bool {
        let Some(function) = self.functions.get(slot as usize) else {
            return true;
        };
        let Some(feedback) = function
            .specialization_feedback
            .get(specialization as usize)
        else {
            return true;
        };
        let hits = feedback.hits;
        let fallbacks = feedback.fallbacks;
        let attempts = hits.saturating_add(fallbacks);
        if attempts < agam_profile::SPECIALIZATION_FEEDBACK_MIN_ATTEMPTS {
            return true;
        }
        if hits == 0 {
            return false;
        }
        hits.saturating_mul(agam_profile::SPECIALIZATION_FEEDBACK_UNFAVORABLE_MULTIPLIER)
            >= attempts
    }

    fn global_optimized_victim(&self) -> Option<CallCacheVictim> {
        let mut victim: Option<CallCacheVictim> = None;
        for (function_index, function) in self.functions.iter().enumerate() {
            if function.mode != CallCacheMode::Optimize {
                continue;
            }
            for key in function.entries.keys() {
                let score = self.optimized_entry_score(function_index, key);
                let replace = victim
                    .as_ref()
                    .map(|current| score < current.score)
                    .unwrap_or(true);
                if replace {
                    victim = Some(CallCacheVictim {
                        function_index,
                        key: *key,
                        score,
                    });
                }
            }
        }
        victim
    }

    fn optimized_entry_score(&self, function_index: usize, key: &CallCacheKey) -> (u32, u64) {
        self.functions
            .get(function_index)
            .and_then(|function| {
                function.entries.get(key).map(|entry| {
                    (
                        agam_profile::apply_specialization_feedback_payoff_with_profiles(
                            entry.payoff_score,
                            function.specialization_guard_hits,
                            function.specialization_guard_fallbacks,
                            function.specialization_feedback_counts(),
                        ),
                        entry.last_touch,
                    )
                })
            })
            .unwrap_or((0, 0))
    }

    fn into_stats(self) -> JitCallCacheStats {
        let mut stats = JitCallCacheStats {
            enabled: true,
            total_calls: 0,
            total_hits: 0,
            total_stores: 0,
            functions: Vec::with_capacity(self.functions.len()),
        };
        for function in self.functions {
            let profile = function.profile_snapshot();
            stats.total_calls += function.calls;
            stats.total_hits += function.hits;
            stats.total_stores += function.stores;
            stats.functions.push(JitFunctionCallCacheStats {
                name: function.name,
                calls: function.calls,
                hits: function.hits,
                stores: function.stores,
                entries: function.entries.len(),
                profile,
            });
        }
        stats
    }
}

#[derive(Clone, Copy)]
struct CallCacheVictim {
    function_index: usize,
    key: CallCacheKey,
    score: (u32, u64),
}

impl CallCacheKey {
    unsafe fn from_raw_parts(args_ptr: *const u64, arg_count: i32) -> Option<Self> {
        if arg_count < 0 || arg_count as usize > MAX_CALL_CACHE_ARGS {
            return None;
        }
        if arg_count > 0 && args_ptr.is_null() {
            return None;
        }
        let mut args = [0_u64; MAX_CALL_CACHE_ARGS];
        if arg_count > 0 {
            let values = unsafe { std::slice::from_raw_parts(args_ptr, arg_count as usize) };
            args[..arg_count as usize].copy_from_slice(values);
        }
        Some(Self {
            len: arg_count as u8,
            args,
        })
    }
}

extern "C" fn rt_print_i64(value: i64) {
    emit_runtime_output(&value.to_string());
}

extern "C" fn rt_print_u64(value: u64) {
    emit_runtime_output(&value.to_string());
}

extern "C" fn rt_print_f64(value: f64) {
    emit_runtime_output(&format!("{value:.17}"));
}

extern "C" fn rt_print_str(value: *const c_char) {
    if value.is_null() {
        emit_runtime_output("null");
    } else {
        let rendered = unsafe { CStr::from_ptr(value) }.to_string_lossy();
        emit_runtime_output(rendered.as_ref());
    }
}

extern "C" fn rt_print_bool(value: u8) {
    emit_runtime_output(if value == 0 { "false" } else { "true" });
}

extern "C" fn rt_print_space() {
    emit_runtime_output(" ");
}

extern "C" fn rt_print_newline() {
    emit_runtime_output("\n");
}

extern "C" fn rt_free(value: *const c_char) {
    if !value.is_null() {
        JIT_FREE_CALL_COUNT.with(|c| *c.borrow_mut() += 1);
    }
}

unsafe extern "C" {
    fn malloc(size: usize) -> *mut std::ffi::c_void;
    fn snprintf(s: *mut c_char, n: usize, format: *const c_char, ...) -> i32;
    fn strtod(nptr: *const c_char, endptr: *mut *mut c_char) -> f64;
}

fn alloc_c_string_bytes(bytes: &[u8]) -> *const c_char {
    let total = bytes.len() + 1;
    unsafe {
        let ptr = malloc(total) as *mut c_char;
        if ptr.is_null() {
            return std::ptr::null();
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr() as *const c_char, ptr, bytes.len());
        *ptr.add(bytes.len()) = 0;
        ptr
    }
}

extern "C" fn rt_str_concat(a: *const c_char, b: *const c_char) -> *const c_char {
    let sa = if a.is_null() {
        b""
    } else {
        unsafe { CStr::from_ptr(a) }.to_bytes()
    };
    let sb = if b.is_null() {
        b""
    } else {
        unsafe { CStr::from_ptr(b) }.to_bytes()
    };
    let mut joined = Vec::with_capacity(sa.len() + sb.len());
    joined.extend_from_slice(sa);
    joined.extend_from_slice(sb);
    alloc_c_string_bytes(&joined)
}

extern "C" fn rt_int_to_str(value: i64) -> *const c_char {
    alloc_c_string_bytes(value.to_string().as_bytes())
}

extern "C" fn rt_float_to_str(value: f64) -> *const c_char {
    let bits = value.to_bits();
    let abs_bits = bits & 0x7fff_ffff_ffff_ffff;
    let neg = (bits >> 63) != 0;
    if abs_bits > 0x7ff0_0000_0000_0000 {
        return alloc_c_string_bytes(b"NaN");
    }
    if abs_bits == 0x7ff0_0000_0000_0000 {
        return alloc_c_string_bytes(if neg { b"-inf" } else { b"inf" });
    }
    if abs_bits == 0 {
        return alloc_c_string_bytes(if neg { b"-0" } else { b"0" });
    }
    unsafe {
        let buf = malloc(64) as *mut c_char;
        if buf.is_null() {
            return std::ptr::null();
        }
        for fmt in [c"%.15g", c"%.16g", c"%.17g"] {
            snprintf(buf, 64, fmt.as_ptr(), value);
            if strtod(buf, std::ptr::null_mut()) == value {
                return buf;
            }
        }
        buf
    }
}

extern "C" fn rt_bool_to_str(value: i8) -> *const c_char {
    alloc_c_string_bytes(if value == 0 { b"false" } else { b"true" })
}

extern "C" fn rt_str_len(value: *const c_char) -> i64 {
    if value.is_null() {
        return 0;
    }
    unsafe { CStr::from_ptr(value) }.to_bytes().len() as i64
}

#[repr(C)]
struct JitArrayHeader {
    refcount: u64,
    len: i64,
    cap: i64,
    elem_size: i64,
    data: *mut u8,
}

extern "C" fn rt_array_alloc(len: i64, cap: i64, elem_size: i64) -> *mut JitArrayHeader {
    let eff_cap = cap.max(len);
    let eff_es = if elem_size > 0 { elem_size } else { 8 };
    let byte_len = (eff_cap.max(1) as usize) * (eff_es as usize);
    let data_vec = vec![0u8; byte_len].into_boxed_slice();
    let data_ptr = Box::into_raw(data_vec) as *mut u8;
    let hdr = Box::new(JitArrayHeader {
        refcount: 1,
        len,
        cap: eff_cap,
        elem_size: eff_es,
        data: data_ptr,
    });
    Box::into_raw(hdr)
}

extern "C" fn rt_array_len(ptr: *const JitArrayHeader) -> i64 {
    if ptr.is_null() {
        0
    } else {
        unsafe { (*ptr).len }
    }
}

extern "C" fn rt_bounds_panic(idx: i64, len: i64) {
    eprintln!("panic: index out of bounds: index {idx} out of range for length {len}");
    std::process::abort();
}

extern "C" fn rt_array_retain(ptr: *mut JitArrayHeader) -> *mut JitArrayHeader {
    if !ptr.is_null() {
        unsafe {
            (*ptr).refcount += 1;
        }
    }
    ptr
}

extern "C" fn rt_array_ensure_unique(ptr: *mut JitArrayHeader) -> *mut JitArrayHeader {
    if ptr.is_null() {
        return ptr;
    }
    unsafe {
        if (*ptr).refcount <= 1 {
            return ptr;
        }
        (*ptr).refcount -= 1;
        let len = (*ptr).len;
        let cap = (*ptr).cap;
        let elem_size = (*ptr).elem_size;
        let new_hdr = rt_array_alloc(len, cap, elem_size);
        if len > 0 {
            let bytes = (len as usize) * (elem_size as usize);
            std::ptr::copy_nonoverlapping((*ptr).data, (*new_hdr).data, bytes);
        }
        new_hdr
    }
}

extern "C" fn rt_array_get(ptr: *const JitArrayHeader, idx: i64) -> i64 {
    if ptr.is_null() {
        return 0;
    }
    unsafe {
        let es = (*ptr).elem_size;
        let p = (*ptr).data.add((idx as usize) * (es as usize));
        match es {
            1 => *(p as *const i8) as i64,
            2 => (p as *const i16).read_unaligned() as i64,
            4 => (p as *const i32).read_unaligned() as i64,
            _ => (p as *const i64).read_unaligned(),
        }
    }
}

extern "C" fn rt_array_set(ptr: *mut JitArrayHeader, idx: i64, val: i64) {
    if !ptr.is_null() {
        unsafe {
            let es = (*ptr).elem_size;
            let p = (*ptr).data.add((idx as usize) * (es as usize));
            match es {
                1 => *(p as *mut u8) = val as u8,
                2 => (p as *mut i16).write_unaligned(val as i16),
                4 => (p as *mut i32).write_unaligned(val as i32),
                _ => (p as *mut i64).write_unaligned(val),
            }
        }
    }
}

fn emit_runtime_output(fragment: &str) {
    let captured = JIT_OUTPUT_CAPTURE.with(|cell| {
        let mut state = cell.borrow_mut();
        if let Some(buffer) = state.as_mut() {
            buffer.push_str(fragment);
            true
        } else {
            false
        }
    });
    if !captured {
        print!("{fragment}");
    }
}

extern "C" fn rt_argc() -> i32 {
    JIT_RUNTIME_ARGS.with(|cell| cell.borrow().argv.len() as i32)
}

extern "C" fn rt_argv(index: i32) -> *const c_char {
    JIT_RUNTIME_ARGS.with(|cell| {
        let state = cell.borrow();
        if index < 0 {
            return std::ptr::null();
        }
        state
            .argv
            .get(index as usize)
            .copied()
            .unwrap_or(std::ptr::null())
    })
}

extern "C" fn rt_parse_int(value: *const c_char) -> i32 {
    if value.is_null() {
        return 0;
    }
    unsafe { CStr::from_ptr(value) }
        .to_string_lossy()
        .trim()
        .parse::<i32>()
        .unwrap_or(0)
}

extern "C" fn rt_clock() -> f64 {
    START_TIME.get_or_init(Instant::now).elapsed().as_secs_f64()
}

extern "C" fn rt_memo_lookup(
    slot: i32,
    args_ptr: *const u64,
    arg_count: i32,
    out_ptr: *mut u64,
) -> u8 {
    let Some(key) = (unsafe { CallCacheKey::from_raw_parts(args_ptr, arg_count) }) else {
        return 0;
    };
    if out_ptr.is_null() {
        return 0;
    }
    JIT_CALL_CACHE.with(|cell| {
        let mut state = cell.borrow_mut();
        let Some(runtime) = state.active.as_mut() else {
            return 0;
        };
        let Some(value) = runtime.lookup(slot, key) else {
            return 0;
        };
        unsafe {
            *out_ptr = value;
        }
        1
    })
}

extern "C" fn rt_memo_store(slot: i32, args_ptr: *const u64, arg_count: i32, result: u64) {
    let Some(key) = (unsafe { CallCacheKey::from_raw_parts(args_ptr, arg_count) }) else {
        return;
    };
    JIT_CALL_CACHE.with(|cell| {
        let mut state = cell.borrow_mut();
        if let Some(runtime) = state.active.as_mut() {
            runtime.store(slot, key, result);
        }
    });
}

extern "C" fn rt_specialization_hit(slot: i32, specialization: i32) {
    JIT_CALL_CACHE.with(|cell| {
        let mut state = cell.borrow_mut();
        if let Some(runtime) = state.active.as_mut() {
            runtime.record_specialization_hit(slot, specialization);
        }
    });
}

extern "C" fn rt_specialization_fallback(slot: i32, specialization: i32) {
    JIT_CALL_CACHE.with(|cell| {
        let mut state = cell.borrow_mut();
        if let Some(runtime) = state.active.as_mut() {
            runtime.record_specialization_fallback(slot, specialization);
        }
    });
}

extern "C" fn rt_specialization_enabled(slot: i32, specialization: i32) -> u8 {
    JIT_CALL_CACHE.with(|cell| {
        let state = cell.borrow();
        state
            .active
            .as_ref()
            .map(|runtime| u8::from(runtime.specialization_guard_enabled(slot, specialization)))
            .unwrap_or(1)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agam_sema::symbol::TypeId;
    use std::collections::HashMap;

    fn specialization_registry(
        function_name: &str,
        stable_groups: Vec<Vec<StableScalarValueProfile>>,
    ) -> SpecializationRegistry {
        SpecializationRegistry {
            by_function: HashMap::from([(
                function_name.to_string(),
                stable_groups
                    .into_iter()
                    .enumerate()
                    .map(
                        |(feedback_index, stable_values)| JitFunctionSpecialization {
                            clone_name: format!("__spec_{function_name}_{feedback_index}"),
                            stable_values,
                            feedback_index,
                        },
                    )
                    .collect(),
            )]),
        }
    }
    use agam_errors::span::SourceId;
    use agam_hir::lower::HirLowering;
    use agam_lexer::Lexer;
    use agam_mir::lower::MirLowering;

    fn run_source(source: &str, args: &[&str]) -> i32 {
        run_source_with_options(source, args, JitOptions::default()).0
    }

    fn run_source_with_options(
        source: &str,
        args: &[&str],
        options: JitOptions,
    ) -> (i32, Option<JitCallCacheStats>) {
        let mir = lower_source_to_mir(source);
        let runtime_args: Vec<String> = std::iter::once("jit-test".to_string())
            .chain(args.iter().map(|arg| (*arg).to_string()))
            .collect();
        let result = run_main_with_options(&mir, &runtime_args, options).expect("jit run failed");
        (result, take_last_call_cache_stats())
    }

    #[test]
    fn test_run_main_with_options_captured_returns_program_stdout() {
        let mir = lower_source_to_mir(
            r#"
fn main() -> i32:
    println("hi")
    return 0
"#,
        );

        let (exit_code, stdout) = run_main_with_options_captured(&mir, &[], JitOptions::default())
            .expect("captured jit run should succeed");

        assert_eq!(exit_code, 0);
        assert_eq!(stdout, "hi\n");
    }

    fn run_named_source(source: &str, function_name: &str) -> JitValue {
        let mir = lower_source_to_mir(source);
        let runtime_args = vec!["jit-test".to_string()];
        run_function(&mir, function_name, &runtime_args).expect("jit run failed")
    }

    fn lower_source_to_mir(source: &str) -> agam_mir::ir::MirModule {
        let source_id = SourceId(0);
        let mut lexer = Lexer::new(source, source_id);
        let mut tokens = Vec::new();
        loop {
            let token = lexer.next_token();
            let is_eof = token.kind == agam_lexer::TokenKind::Eof;
            tokens.push(token);
            if is_eof {
                break;
            }
        }
        let mut parser = agam_parser::Parser::new(tokens);
        let module = parser.parse_module(source_id).expect("parse failed");

        let mut hir = HirLowering::new();
        let hir = hir.lower_module(&module);

        let mut mir = MirLowering::new();
        let mut mir = mir.lower_module(&hir);
        let _ = agam_mir::opt::optimize_module(&mut mir);
        mir
    }

    fn manual_module(functions: Vec<MirFunction>) -> MirModule {
        MirModule {
            functions,
            enum_layouts: HashMap::new(),
            struct_layouts: HashMap::new(),
        }
    }

    fn manual_function(name: &str, return_ty: TypeId, blocks: Vec<BasicBlock>) -> MirFunction {
        MirFunction {
            name: name.to_string(),
            generics: Vec::new(),
            params: Vec::new(),
            return_ty,
            entry: BlockId(0),
            blocks,
            target: Default::default(),
            gpu_config: None,
        }
    }

    fn i32_ty() -> TypeId {
        TypeId(4)
    }

    fn any_ty() -> TypeId {
        TypeId(7)
    }

    #[test]
    fn test_jit_returns_main_result() {
        assert_eq!(run_source("fn main(): return 42", &[]), 42);
    }

    #[test]
    fn test_jit_extracts_enum_tag_from_packed_enum() {
        let module = manual_module(vec![manual_function(
            "main",
            i32_ty(),
            vec![BasicBlock {
                id: BlockId(0),
                instructions: vec![
                    Instruction {
                        result: ValueId(0),
                        ty: i32_ty(),
                        op: Op::ConstInt(99),
                    },
                    Instruction {
                        result: ValueId(1),
                        ty: any_ty(),
                        op: Op::EnumConstruct {
                            tag: 5,
                            payload: vec![ValueId(0)],
                        },
                    },
                    Instruction {
                        result: ValueId(2),
                        ty: i32_ty(),
                        op: Op::EnumTag(ValueId(1)),
                    },
                ],
                terminator: Terminator::Return(ValueId(2)),
            }],
        )]);

        assert_eq!(run_main(&module, &[]).expect("jit run failed"), 5);
    }

    #[test]
    fn test_jit_extracts_i32_enum_payload_from_packed_enum() {
        let module = manual_module(vec![manual_function(
            "payload",
            i32_ty(),
            vec![BasicBlock {
                id: BlockId(0),
                instructions: vec![
                    Instruction {
                        result: ValueId(0),
                        ty: i32_ty(),
                        op: Op::ConstInt(-7),
                    },
                    Instruction {
                        result: ValueId(1),
                        ty: any_ty(),
                        op: Op::EnumConstruct {
                            tag: 2,
                            payload: vec![ValueId(0)],
                        },
                    },
                    Instruction {
                        result: ValueId(2),
                        ty: i32_ty(),
                        op: Op::EnumPayload {
                            value: ValueId(1),
                            field_index: 0,
                        },
                    },
                ],
                terminator: Terminator::Return(ValueId(2)),
            }],
        )]);

        let value = run_function(&module, "payload", &[]).expect("jit run failed");
        assert_eq!(value, JitValue::Int(-7));
    }

    #[test]
    fn test_jit_switch_terminator_selects_matching_case() {
        let module = manual_module(vec![manual_function(
            "main",
            i32_ty(),
            vec![
                BasicBlock {
                    id: BlockId(0),
                    instructions: vec![Instruction {
                        result: ValueId(0),
                        ty: i32_ty(),
                        op: Op::ConstInt(2),
                    }],
                    terminator: Terminator::Switch {
                        discriminant: ValueId(0),
                        cases: vec![(1, BlockId(1)), (2, BlockId(2))],
                        default: BlockId(3),
                    },
                },
                BasicBlock {
                    id: BlockId(1),
                    instructions: vec![Instruction {
                        result: ValueId(1),
                        ty: i32_ty(),
                        op: Op::ConstInt(10),
                    }],
                    terminator: Terminator::Return(ValueId(1)),
                },
                BasicBlock {
                    id: BlockId(2),
                    instructions: vec![Instruction {
                        result: ValueId(2),
                        ty: i32_ty(),
                        op: Op::ConstInt(20),
                    }],
                    terminator: Terminator::Return(ValueId(2)),
                },
                BasicBlock {
                    id: BlockId(3),
                    instructions: vec![Instruction {
                        result: ValueId(3),
                        ty: i32_ty(),
                        op: Op::ConstInt(30),
                    }],
                    terminator: Terminator::Return(ValueId(3)),
                },
            ],
        )]);

        assert_eq!(run_main(&module, &[]).expect("jit run failed"), 20);
    }

    #[test]
    fn test_jit_handles_loops_with_mutable_by_default_lets() {
        let source = r#"
fn main() -> i32:
    let sum: i32 = 0
    let i: i32 = 0
    while i < 5:
        sum = sum + i
        i = i + 1
    return sum
"#;
        assert_eq!(run_source(source, &[]), 10);
    }

    #[test]
    fn test_jit_handles_function_calls() {
        let source = r#"
fn add(x: i32) -> i32:
    return x + 1

fn main() -> i32:
    return add(41)
"#;
        assert_eq!(run_source(source, &[]), 42);
    }

    #[test]
    fn test_jit_can_run_named_zero_arg_bool_function() {
        let source = r#"
@test
fn test_truth() -> bool:
    return true
"#;
        assert_eq!(run_named_source(source, "test_truth"), JitValue::Bool(true));
    }

    #[test]
    fn test_jit_runtime_args_and_parse_int() {
        let source = r#"
fn main() -> i32:
    return parse_int(argv(1)) + argc()
"#;
        assert_eq!(run_source(source, &["41"]), 43);
    }

    #[test]
    fn test_jit_handles_i64_loops_with_default_int_literals() {
        let source = r#"
fn main() -> i32:
    let n: i64 = 10
    let total: i64 = 0
    let i: i64 = 0
    while i < n:
        total = total + 1
        i = i + 1
    if total == 10:
        return 0
    return 1
"#;
        assert_eq!(run_source(source, &[]), 0);
    }

    #[test]
    fn test_jit_handles_sum_loop_benchmark_shape() {
        let source = r#"
fn sum_loop(n: i64) -> i64:
    let total: i64 = 0
    let state: i64 = (n % 7919) + 1
    let i: i64 = 0
    while i < n:
        state = (state * 57 + i * 13 + 17) % 1000003
        total = total + (state % 1024)
        i = i + 1
    return total

fn main() -> i32:
    if sum_loop(10) == 5710:
        return 0
    return 1
"#;
        assert_eq!(run_source(source, &[]), 0);
    }

    #[test]
    fn test_call_cache_hits_repeated_pure_calls() {
        let source = r#"
fn hot(n: i64) -> i64:
    let total: i64 = 0
    let i: i64 = 0
    while i < 2000:
        total = total + ((n * 17) + i) % 97
        i = i + 1
    return total

fn main() -> i32:
    let acc: i64 = 0
    let i: i64 = 0
    while i < 64:
        acc = acc + hot(33)
        i = i + 1
    if acc > 0:
        return 0
    return 1
"#;
        let (result, stats) = run_source_with_options(
            source,
            &[],
            JitOptions {
                call_cache: true,
                call_cache_capacity: 32,
                call_cache_warmup: 2,
                ..Default::default()
            },
        );
        assert_eq!(result, 0);
        let stats = stats.expect("expected call-cache stats");
        let hot = stats
            .functions
            .iter()
            .find(|function| function.name == "hot")
            .expect("missing hot cache stats");
        assert!(hot.hits > 0, "expected repeated cached hits, got {hot:?}");
        assert!(hot.stores > 0, "expected cached stores, got {hot:?}");
    }

    #[test]
    fn test_call_cache_skips_impure_runtime_calls() {
        let source = r#"
fn nowish() -> f64:
    return clock()

fn main() -> i32:
    let a: f64 = nowish()
    let b: f64 = nowish()
    if b >= a:
        return 0
    return 1
"#;
        let (result, stats) = run_source_with_options(
            source,
            &[],
            JitOptions {
                call_cache: true,
                call_cache_capacity: 32,
                call_cache_warmup: 0,
                ..Default::default()
            },
        );
        assert_eq!(result, 0);
        let stats = stats.expect("expected call-cache stats");
        assert!(
            stats
                .functions
                .iter()
                .all(|function| function.name != "nowish"),
            "impure clock-based function should not be cacheable: {stats:?}"
        );
    }

    #[test]
    fn test_call_cache_allows_stable_process_arg_reads() {
        let source = r#"
fn arg_count() -> i32:
    return argc()

fn main() -> i32:
    let total: i32 = 0
    let i: i32 = 0
    while i < 32:
        total = total + arg_count()
        i = i + 1
    if total > 0:
        return 0
    return 1
"#;
        let (result, stats) = run_source_with_options(
            source,
            &["value"],
            JitOptions {
                call_cache: true,
                call_cache_capacity: 8,
                call_cache_warmup: 0,
                ..Default::default()
            },
        );
        assert_eq!(result, 0);
        let stats = stats.expect("expected call-cache stats");
        let arg_count = stats
            .functions
            .iter()
            .find(|function| function.name == "arg_count")
            .expect("missing arg_count cache stats");
        assert!(
            arg_count.hits > 0,
            "stable argc-based function should participate in automatic caching: {arg_count:?}"
        );
    }

    #[test]
    fn test_call_cache_can_wrap_selected_pure_caller_without_selecting_callee() {
        let source = r#"
fn inner(n: i64) -> i64:
    return n + 1

fn outer(n: i64) -> i64:
    return inner(n) + 1

fn main() -> i32:
    let acc: i64 = 0
    let i: i64 = 0
    while i < 32:
        acc = acc + outer(7)
        i = i + 1
    if acc > 0:
        return 0
    return 1
"#;
        let (result, stats) = run_source_with_options(
            source,
            &[],
            JitOptions {
                call_cache_only: vec!["outer".into()],
                call_cache_capacity: 8,
                call_cache_warmup: 0,
                ..Default::default()
            },
        );
        assert_eq!(result, 0);
        let stats = stats.expect("expected call-cache stats");
        let outer = stats
            .functions
            .iter()
            .find(|function| function.name == "outer")
            .expect("missing outer cache stats");
        assert!(
            outer.hits > 0,
            "selected pure caller should stay cacheable even when its callee is not selected: {outer:?}"
        );
        assert!(
            stats
                .functions
                .iter()
                .all(|function| function.name != "inner"),
            "non-selected pure callee should not be forced into the cache plan: {stats:?}"
        );
    }

    #[test]
    fn test_call_cache_basic_mode_adapts_away_from_unique_inputs() {
        let source = r#"
fn hot(n: i64) -> i64:
    let total: i64 = 0
    let i: i64 = 0
    while i < 64:
        total = total + ((n * 3) + i) % 19
        i = i + 1
    return total

fn main() -> i32:
    let acc: i64 = 0
    let i: i64 = 0
    while i < 32:
        acc = acc + hot(i)
        i = i + 1
    if acc > 0:
        return 0
    return 1
"#;
        let (result, stats) = run_source_with_options(
            source,
            &[],
            JitOptions {
                call_cache: true,
                call_cache_capacity: 8,
                call_cache_warmup: 0,
                ..Default::default()
            },
        );
        assert_eq!(result, 0);
        let stats = stats.expect("expected call-cache stats");
        let hot = stats
            .functions
            .iter()
            .find(|function| function.name == "hot")
            .expect("missing hot cache stats");
        assert_eq!(
            hot.stores, 0,
            "unique inputs should not be admitted: {hot:?}"
        );
        assert_eq!(
            hot.entries, 0,
            "unique inputs should not occupy cache space: {hot:?}"
        );
        assert!(hot.profile.unique_keys >= 8);
    }

    #[test]
    fn test_call_cache_profile_emits_specialization_hint_for_stable_value() {
        let source = r#"
fn hot(n: i64) -> i64:
    let total: i64 = 0
    let i: i64 = 0
    while i < 64:
        total = total + ((n * 5) + i) % 23
        i = i + 1
    return total

fn main() -> i32:
    let acc: i64 = 0
    let i: i64 = 0
    while i < 32:
        acc = acc + hot(33)
        i = i + 1
    if acc > 0:
        return 0
    return 1
"#;
        let (result, stats) = run_source_with_options(
            source,
            &[],
            JitOptions {
                call_cache: true,
                call_cache_capacity: 8,
                call_cache_warmup: 0,
                ..Default::default()
            },
        );
        assert_eq!(result, 0);
        let stats = stats.expect("expected call-cache stats");
        let hot = stats
            .functions
            .iter()
            .find(|function| function.name == "hot")
            .expect("missing hot cache stats");
        assert!(
            !hot.profile.stable_values.is_empty(),
            "expected stable value profile: {hot:?}"
        );
        assert!(
            !matches!(
                hot.profile.specialization_hint,
                CallCacheSpecializationHint::None
            ),
            "expected specialization hint from repeated stable argument: {hot:?}"
        );
    }

    #[test]
    fn test_jit_compiles_guarded_specialized_clone_from_profile_plan() {
        let source = r#"
fn hot(n: i64) -> i64:
    return (n * 3) + 1

fn main() -> i32:
    if hot(33) == 100:
        return 0
    return 1
"#;
        let mir = lower_source_to_mir(source);
        let compiled = CompiledJitModule::compile(
            &mir,
            JitOptions {
                call_cache_optimize_only: vec!["hot".into()],
                call_cache_specializations: vec![CallCacheSpecializationPlan {
                    name: "hot".into(),
                    stable_values: vec![StableScalarValueProfile {
                        index: 0,
                        raw_bits: 33,
                        matches: 24,
                    }],
                }],
                ..Default::default()
            },
        )
        .expect("jit compile failed");

        assert!(
            compiled
                .function_ptrs
                .keys()
                .any(|name| name.starts_with("__agam_spec_hot_")),
            "expected a compiled specialized clone, got {:?}",
            compiled.function_ptrs.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_jit_compiles_multiple_specialization_clones_for_same_function() {
        let source = r#"
fn hot(a: i64, b: i64) -> i64:
    return (a * 3) + b

fn main() -> i32:
    if hot(7, 9) == 30:
        return 0
    return 1
"#;
        let mir = lower_source_to_mir(source);
        let specific_clone = specialization_clone_name(
            "hot",
            &[
                StableScalarValueProfile {
                    index: 0,
                    raw_bits: 7,
                    matches: 24,
                },
                StableScalarValueProfile {
                    index: 1,
                    raw_bits: 9,
                    matches: 20,
                },
            ],
        );
        let broad_clone = specialization_clone_name(
            "hot",
            &[StableScalarValueProfile {
                index: 0,
                raw_bits: 7,
                matches: 16,
            }],
        );
        let compiled = CompiledJitModule::compile(
            &mir,
            JitOptions {
                call_cache_optimize_only: vec!["hot".into()],
                call_cache_specializations: vec![
                    CallCacheSpecializationPlan {
                        name: "hot".into(),
                        stable_values: vec![StableScalarValueProfile {
                            index: 0,
                            raw_bits: 7,
                            matches: 16,
                        }],
                    },
                    CallCacheSpecializationPlan {
                        name: "hot".into(),
                        stable_values: vec![
                            StableScalarValueProfile {
                                index: 0,
                                raw_bits: 7,
                                matches: 24,
                            },
                            StableScalarValueProfile {
                                index: 1,
                                raw_bits: 9,
                                matches: 20,
                            },
                        ],
                    },
                ],
                ..Default::default()
            },
        )
        .expect("jit compile failed");

        assert!(compiled.function_ptrs.contains_key(&specific_clone));
        assert!(compiled.function_ptrs.contains_key(&broad_clone));
    }

    #[test]
    fn test_jit_specialization_registry_prefers_more_specific_plans_first() {
        let mir = lower_source_to_mir(
            r#"
fn hot(a: i64, b: i64) -> i64:
    return a + b

fn main() -> i32:
    if hot(7, 9) > 0:
        return 0
    return 1
"#,
        );
        let layouts = analyze_module(&mir);
        let registry = build_specialization_registry(
            &mir,
            &layouts,
            &[
                CallCacheSpecializationPlan {
                    name: "hot".into(),
                    stable_values: vec![StableScalarValueProfile {
                        index: 0,
                        raw_bits: 7,
                        matches: 12,
                    }],
                },
                CallCacheSpecializationPlan {
                    name: "hot".into(),
                    stable_values: vec![
                        StableScalarValueProfile {
                            index: 0,
                            raw_bits: 7,
                            matches: 18,
                        },
                        StableScalarValueProfile {
                            index: 1,
                            raw_bits: 9,
                            matches: 18,
                        },
                    ],
                },
            ],
        );

        let hot = registry
            .by_function
            .get("hot")
            .expect("missing specializations for hot");
        assert_eq!(hot.len(), 2);
        assert_eq!(hot[0].stable_values.len(), 2);
        assert_eq!(hot[1].stable_values.len(), 1);
    }

    #[test]
    fn test_jit_specialized_clone_guard_keeps_non_matching_inputs_generic() {
        let source = r#"
fn hot(n: i64) -> i64:
    let total: i64 = 0
    let i: i64 = 0
    while i < 64:
        total = total + ((n * 5) + i) % 23
        i = i + 1
    return total

fn main() -> i32:
    let bias: i64 = argc()
    let matched: i64 = hot(32 + bias)
    let fallback: i64 = hot(6 + bias)
    if matched != fallback:
        return 0
    return 1
"#;
        let (result, stats) = run_source_with_options(
            source,
            &[],
            JitOptions {
                call_cache_optimize_only: vec!["hot".into()],
                call_cache_specializations: vec![CallCacheSpecializationPlan {
                    name: "hot".into(),
                    stable_values: vec![StableScalarValueProfile {
                        index: 0,
                        raw_bits: 33,
                        matches: 24,
                    }],
                }],
                call_cache_warmup: 0,
                ..Default::default()
            },
        );
        assert_eq!(result, 0);
        let stats = stats.expect("expected specialization stats");
        let hot = stats
            .functions
            .iter()
            .find(|function| function.name == "hot")
            .expect("missing hot specialization stats");
        assert_eq!(hot.profile.specialization_guard_hits, 1);
        assert_eq!(hot.profile.specialization_guard_fallbacks, 1);
    }

    #[test]
    fn test_jit_specialization_guard_disables_after_unfavorable_feedback() {
        let source = r#"
fn hot(n: i64) -> i64:
    let total: i64 = 0
    let i: i64 = 0
    while i < 64:
        total = total + ((n * 5) + i) % 23
        i = i + 1
    return total

fn main() -> i32:
    let acc: i64 = 0
    let i: i64 = 0
    while i < 16:
        acc = acc + hot(i)
        i = i + 1
    if acc > 0:
        return 0
    return 1
"#;
        let (result, stats) = run_source_with_options(
            source,
            &[],
            JitOptions {
                call_cache_only: vec!["hot".into()],
                call_cache_specializations: vec![CallCacheSpecializationPlan {
                    name: "hot".into(),
                    stable_values: vec![StableScalarValueProfile {
                        index: 0,
                        raw_bits: 33,
                        matches: 24,
                    }],
                }],
                call_cache_warmup: 0,
                ..Default::default()
            },
        );
        assert_eq!(result, 0);
        let stats = stats.expect("expected specialization stats");
        let hot = stats
            .functions
            .iter()
            .find(|function| function.name == "hot")
            .expect("missing hot specialization stats");
        assert_eq!(hot.profile.specialization_guard_hits, 0);
        assert_eq!(
            hot.profile.specialization_guard_fallbacks,
            agam_profile::SPECIALIZATION_FEEDBACK_MIN_ATTEMPTS,
            "expected specialization guard to stop recording fallback noise once it is disabled: {hot:?}"
        );
    }

    #[test]
    fn test_jit_disables_only_unfavorable_narrow_specialization_clone() {
        let source = r#"
fn hot(a: i64, b: i64) -> i64:
    let total: i64 = 0
    let i: i64 = 0
    while i < 32:
        total = total + ((a * 5) + (b * 3) + i) % 23
        i = i + 1
    return total

fn main() -> i32:
    let acc: i64 = 0
    let i: i64 = 0
    while i < 16:
        acc = acc + hot(7, i + 32)
        i = i + 1
    if acc > 0:
        return 0
    return 1
"#;
        let (result, stats) = run_source_with_options(
            source,
            &[],
            JitOptions {
                call_cache_only: vec!["hot".into()],
                call_cache_specializations: vec![
                    CallCacheSpecializationPlan {
                        name: "hot".into(),
                        stable_values: vec![
                            StableScalarValueProfile {
                                index: 0,
                                raw_bits: 7,
                                matches: 24,
                            },
                            StableScalarValueProfile {
                                index: 1,
                                raw_bits: 9,
                                matches: 20,
                            },
                        ],
                    },
                    CallCacheSpecializationPlan {
                        name: "hot".into(),
                        stable_values: vec![StableScalarValueProfile {
                            index: 0,
                            raw_bits: 7,
                            matches: 16,
                        }],
                    },
                ],
                call_cache_warmup: 0,
                ..Default::default()
            },
        );
        assert_eq!(result, 0);
        let stats = stats.expect("expected specialization stats");
        let hot = stats
            .functions
            .iter()
            .find(|function| function.name == "hot")
            .expect("missing hot specialization stats");
        assert_eq!(
            hot.profile.specialization_guard_hits, 16,
            "expected the broad clone to keep matching after the narrow clone disables itself: {hot:?}"
        );
        assert_eq!(
            hot.profile.specialization_guard_fallbacks,
            agam_profile::SPECIALIZATION_FEEDBACK_MIN_ATTEMPTS,
            "expected only the narrow clone to accumulate fallback noise before disablement: {hot:?}"
        );
    }

    #[test]
    fn test_call_cache_optimize_mode_works_without_basic_flag() {
        let source = r#"
fn hot(n: i64) -> i64:
    let total: i64 = 0
    let i: i64 = 0
    while i < 256:
        total = total + ((n * 5) + i) % 31
        i = i + 1
    return total

fn main() -> i32:
    let acc: i64 = 0
    let i: i64 = 0
    while i < 32:
        acc = acc + hot(7)
        i = i + 1
    if acc > 0:
        return 0
    return 1
"#;
        let (result, stats) = run_source_with_options(
            source,
            &[],
            JitOptions {
                call_cache_optimize: true,
                call_cache_capacity: 8,
                call_cache_warmup: 0,
                ..Default::default()
            },
        );
        assert_eq!(result, 0);
        let stats = stats.expect("expected call-cache stats");
        let hot = stats
            .functions
            .iter()
            .find(|function| function.name == "hot")
            .expect("missing hot cache stats");
        assert!(
            hot.hits > 0,
            "expected optimize mode to cache repeated input: {hot:?}"
        );
        assert!(
            hot.entries <= 1,
            "expected optimized cache to keep the hot key small: {hot:?}"
        );
    }

    #[test]
    fn test_call_cache_optimize_pending_candidates_stay_bounded() {
        let mut runtime = CallCacheRuntime::new(
            &["hot".to_string()],
            &[CallCacheMode::Optimize],
            &SpecializationRegistry::default(),
            4,
            0,
        );
        for value in 0..64u64 {
            let key = CallCacheKey {
                len: 1,
                args: [value, 0, 0, 0],
            };
            runtime.lookup(0, key);
            runtime.store(0, key, value);
        }

        let function = &runtime.functions[0];
        let pending_candidates = function.pending_candidates.iter().flatten().count();
        assert!(
            pending_candidates <= MAX_PENDING_CALL_CACHE_CANDIDATES,
            "pending candidates grew past the fixed bound: {pending_candidates}"
        );
        assert_eq!(
            function.entries.len(),
            0,
            "unique inputs should not bypass the repeated-input admission policy"
        );
    }

    #[test]
    fn test_optimize_mode_uses_favorable_specialization_feedback_for_admission() {
        let mut runtime = CallCacheRuntime::new(
            &["hot".to_string()],
            &[CallCacheMode::Optimize],
            &SpecializationRegistry::default(),
            4,
            0,
        );
        for _ in 0..8 {
            runtime.record_specialization_hit(0, 0);
        }
        let key = CallCacheKey {
            len: 1,
            args: [33, 0, 0, 0],
        };

        runtime.lookup(0, key);
        runtime.store(0, key, 99);
        runtime.lookup(0, key);
        runtime.store(0, key, 99);

        assert_eq!(runtime.functions[0].entries.len(), 1);
    }

    #[test]
    fn test_optimize_mode_rejects_unfavorable_specialization_feedback() {
        let mut runtime = CallCacheRuntime::new(
            &["hot".to_string()],
            &[CallCacheMode::Optimize],
            &SpecializationRegistry::default(),
            4,
            0,
        );
        for _ in 0..8 {
            runtime.record_specialization_fallback(0, 0);
        }
        let key = CallCacheKey {
            len: 1,
            args: [33, 0, 0, 0],
        };

        runtime.lookup(0, key);
        runtime.store(0, key, 99);
        runtime.lookup(0, key);
        runtime.store(0, key, 99);

        assert_eq!(runtime.functions[0].entries.len(), 0);
    }

    #[test]
    fn test_optimize_mode_uses_favorable_clone_feedback_over_neutral_aggregate() {
        let registry = specialization_registry(
            "hot",
            vec![
                vec![StableScalarValueProfile {
                    index: 0,
                    raw_bits: 7,
                    matches: 16,
                }],
                vec![StableScalarValueProfile {
                    index: 0,
                    raw_bits: 33,
                    matches: 16,
                }],
            ],
        );
        let mut runtime = CallCacheRuntime::new(
            &["hot".to_string()],
            &[CallCacheMode::Optimize],
            &registry,
            4,
            0,
        );
        for _ in 0..8 {
            runtime.record_specialization_fallback(0, 0);
            runtime.record_specialization_hit(0, 1);
        }
        let key = CallCacheKey {
            len: 1,
            args: [33, 0, 0, 0],
        };

        runtime.lookup(0, key);
        runtime.store(0, key, 99);
        runtime.lookup(0, key);
        runtime.store(0, key, 99);

        assert_eq!(runtime.functions[0].entries.len(), 1);
    }

    #[test]
    fn test_global_optimized_victim_prefers_unfavorable_specialization_feedback() {
        let mut runtime = CallCacheRuntime::new(
            &["cold".to_string(), "hot".to_string()],
            &[CallCacheMode::Optimize, CallCacheMode::Optimize],
            &SpecializationRegistry::default(),
            2,
            0,
        );
        let cold_key = CallCacheKey {
            len: 1,
            args: [7, 0, 0, 0],
        };
        let hot_key = CallCacheKey {
            len: 1,
            args: [33, 0, 0, 0],
        };
        runtime.functions[0].entries.insert(
            cold_key,
            CallCacheEntry {
                value: 1,
                hits: 4,
                last_touch: 10,
                payoff_score: 12,
            },
        );
        runtime.functions[1].entries.insert(
            hot_key,
            CallCacheEntry {
                value: 2,
                hits: 4,
                last_touch: 20,
                payoff_score: 12,
            },
        );
        runtime.functions[0].specialization_guard_hits = 0;
        runtime.functions[0].specialization_guard_fallbacks = 8;
        runtime.functions[1].specialization_guard_hits = 8;
        runtime.functions[1].specialization_guard_fallbacks = 0;

        let victim = runtime
            .global_optimized_victim()
            .expect("expected an optimized victim");
        assert_eq!(victim.function_index, 0);
        assert_eq!(victim.key, cold_key);
    }

    #[test]
    fn test_global_optimized_victim_preserves_favorable_broad_clone_signal() {
        let registry = specialization_registry(
            "hot",
            vec![
                vec![
                    StableScalarValueProfile {
                        index: 0,
                        raw_bits: 7,
                        matches: 24,
                    },
                    StableScalarValueProfile {
                        index: 1,
                        raw_bits: 9,
                        matches: 20,
                    },
                ],
                vec![StableScalarValueProfile {
                    index: 0,
                    raw_bits: 7,
                    matches: 16,
                }],
            ],
        );
        let mut runtime = CallCacheRuntime::new(
            &["cold".to_string(), "hot".to_string()],
            &[CallCacheMode::Optimize, CallCacheMode::Optimize],
            &registry,
            2,
            0,
        );
        let cold_key = CallCacheKey {
            len: 1,
            args: [7, 0, 0, 0],
        };
        let hot_key = CallCacheKey {
            len: 1,
            args: [33, 0, 0, 0],
        };
        runtime.functions[0].entries.insert(
            cold_key,
            CallCacheEntry {
                value: 1,
                hits: 4,
                last_touch: 10,
                payoff_score: 20,
            },
        );
        runtime.functions[1].entries.insert(
            hot_key,
            CallCacheEntry {
                value: 2,
                hits: 4,
                last_touch: 20,
                payoff_score: 12,
            },
        );
        runtime.functions[1].specialization_guard_hits = 8;
        runtime.functions[1].specialization_guard_fallbacks = 8;
        runtime.functions[1].specialization_feedback[0].fallbacks = 8;
        runtime.functions[1].specialization_feedback[1].hits = 8;

        let victim = runtime
            .global_optimized_victim()
            .expect("expected an optimized victim");
        assert_eq!(victim.function_index, 0);
        assert_eq!(victim.key, cold_key);
    }

    #[test]
    fn test_jit_syscall_warning_diagnostic_and_nyaya_proof() {
        let proof = jit_syscall_nyaya_proof();
        assert!(proof.fact.contains("Op::Syscall"));
        assert!(proof.reason.contains("Cranelift"));
        assert!(proof.law.contains("LLVM"));
        assert!(proof.fix.is_some());
        let formatted = format_jit_syscall_warning();
        assert!(formatted.contains("[Fact / Pratijñā]"));
        assert!(formatted.contains("[Reason / Hetu]"));
        assert!(formatted.contains("[Fix / Udāharaṇa]"));
        assert!(formatted.contains("[Law / Nigamana]"));
        assert!(formatted.contains("Op::Syscall"));
        assert!(formatted.contains("LLVM AOT"));
    }

    #[test]
    fn test_jit_syscall_op_warning_fires_on_compilation() {
        let before_count = syscall_warning_count();
        let module = manual_module(vec![manual_function(
            "main",
            i32_ty(),
            vec![BasicBlock {
                id: BlockId(0),
                instructions: vec![
                    Instruction {
                        result: ValueId(0),
                        ty: i32_ty(),
                        op: Op::ConstInt(1),
                    },
                    Instruction {
                        result: ValueId(1),
                        ty: i32_ty(),
                        op: Op::Syscall {
                            number: ValueId(0),
                            args: vec![],
                            dst: ValueId(1),
                        },
                    },
                ],
                terminator: Terminator::Return(ValueId(1)),
            }],
        )]);

        let compiled = CompiledJitModule::compile(&module, JitOptions::default());
        assert!(compiled.is_err(), "Op::Syscall must fail in Cranelift JIT instead of silently returning 0");
        assert!(syscall_warning_count() > before_count);
        let err = compiled.err().unwrap_or_default();
        assert!(err.contains("Op::Syscall"), "unexpected error: {err}");
        assert!(err.contains("LLVM AOT"), "unexpected error: {err}");
    }

    #[test]
    fn test_jit_arc_opcodes_execution_parity() {
        // Build a function using ArcAlloc, ArcRetain, ArcRelease, and StackDrop
        let module_arc = manual_module(vec![manual_function(
            "main",
            i32_ty(),
            vec![BasicBlock {
                id: BlockId(0),
                instructions: vec![
                    Instruction {
                        result: ValueId(0),
                        ty: i32_ty(),
                        op: Op::ArcAlloc {
                            name: "buf".into(),
                            ty: i32_ty(),
                        },
                    },
                    Instruction {
                        result: ValueId(1),
                        ty: i32_ty(),
                        op: Op::ConstInt(42),
                    },
                    Instruction {
                        result: ValueId(2),
                        ty: i32_ty(),
                        op: Op::StoreLocal {
                            name: "buf".into(),
                            value: ValueId(1),
                        },
                    },
                    Instruction {
                        result: ValueId(3),
                        ty: i32_ty(),
                        op: Op::LoadLocal("buf".into()),
                    },
                    Instruction {
                        result: ValueId(4),
                        ty: i32_ty(),
                        op: Op::ArcRetain { value: ValueId(3) },
                    },
                    Instruction {
                        result: ValueId(5),
                        ty: TypeId(0),
                        op: Op::ArcRelease { value: ValueId(4) },
                    },
                    Instruction {
                        result: ValueId(6),
                        ty: TypeId(0),
                        op: Op::StackDrop { value: ValueId(0) },
                    },
                ],
                terminator: Terminator::Return(ValueId(4)),
            }],
        )]);

        // Build equivalent function using classic Alloca
        let module_classic = manual_module(vec![manual_function(
            "main",
            i32_ty(),
            vec![BasicBlock {
                id: BlockId(0),
                instructions: vec![
                    Instruction {
                        result: ValueId(0),
                        ty: i32_ty(),
                        op: Op::Alloca {
                            name: "buf".into(),
                            ty: i32_ty(),
                        },
                    },
                    Instruction {
                        result: ValueId(1),
                        ty: i32_ty(),
                        op: Op::ConstInt(42),
                    },
                    Instruction {
                        result: ValueId(2),
                        ty: i32_ty(),
                        op: Op::StoreLocal {
                            name: "buf".into(),
                            value: ValueId(1),
                        },
                    },
                    Instruction {
                        result: ValueId(3),
                        ty: i32_ty(),
                        op: Op::LoadLocal("buf".into()),
                    },
                ],
                terminator: Terminator::Return(ValueId(3)),
            }],
        )]);

        let compiled_arc = CompiledJitModule::compile(&module_arc, JitOptions::default())
            .expect("JIT compilation of Arc opcodes module should succeed");
        let compiled_classic = CompiledJitModule::compile(&module_classic, JitOptions::default())
            .expect("JIT compilation of classic module should succeed");

        let res_arc = compiled_arc.run_function("main", &[]);
        let res_classic = compiled_classic.run_function("main", &[]);

        assert_eq!(res_arc, Ok(JitValue::Int(42)));
        assert_eq!(res_arc, res_classic);
    }

    #[test]
    fn test_stack_drop_destructor_string() {
        test_reset_free_call_count();
        let b0 = BlockId(0);
        let v_alloc = ValueId(0);
        let v_lit = ValueId(1);
        let v_store = ValueId(2);
        let v_loaded = ValueId(3);
        let v_drop = ValueId(4);
        let v_ret = ValueId(5);

        let module = MirModule {
            functions: vec![MirFunction {
                name: "main".into(),
                generics: vec![],
                params: vec![],
                return_ty: i32_ty(),
                entry: b0,
                blocks: vec![BasicBlock {
                    id: b0,
                    instructions: vec![
                        Instruction {
                            result: v_alloc,
                            ty: TypeId(3), // Str
                            op: Op::ArcAlloc {
                                name: "s".into(),
                                ty: TypeId(3),
                            },
                        },
                        Instruction {
                            result: v_lit,
                            ty: TypeId(3), // Str
                            op: Op::ConstString("hello_drop".into()),
                        },
                        Instruction {
                            result: v_store,
                            ty: TypeId(3),
                            op: Op::StoreLocal {
                                name: "s".into(),
                                value: v_lit,
                            },
                        },
                        Instruction {
                            result: v_loaded,
                            ty: TypeId(3),
                            op: Op::LoadLocal("s".into()),
                        },
                        Instruction {
                            result: v_drop,
                            ty: TypeId(0),
                            op: Op::StackDrop { value: v_loaded },
                        },
                        Instruction {
                            result: v_ret,
                            ty: i32_ty(),
                            op: Op::ConstInt(0),
                        },
                    ],
                    terminator: Terminator::Return(v_ret),
                }],
                target: Default::default(),
                gpu_config: None,
            }],
            struct_layouts: HashMap::new(),
            enum_layouts: HashMap::new(),
        };

        let compiled_res = CompiledJitModule::compile(&module, JitOptions::default());
        assert!(compiled_res.is_ok(), "JIT compilation should succeed");
        let Ok(compiled) = compiled_res else { return };

        let res = compiled.run_function("main", &[]);
        assert_eq!(res, Ok(JitValue::Int(0)));
        assert_eq!(
            test_get_free_call_count(),
            1,
            "free destructor hook should have been called for StackDrop on Str"
        );
    }

    #[test]
    fn test_stack_drop_destructor_struct_custom_hook_emitted() {
        let b0 = BlockId(0);
        let b_drop = BlockId(0);

        let v_p = ValueId(0);
        let v_drop_str = ValueId(10);
        let v_call = ValueId(11);

        let point_ty = TypeId(50);

        let drop_fn = MirFunction {
            name: "__agam_drop_Point".into(),
            generics: vec![],
            params: vec![MirParam {
                name: "p".into(),
                value: v_p,
                ty: point_ty,
                gpu_abi: Default::default(),
                memory_type: None,
            }],
            return_ty: TypeId(0),
            entry: b_drop,
            blocks: vec![BasicBlock {
                id: b_drop,
                instructions: vec![
                    Instruction {
                        result: v_drop_str,
                        ty: TypeId(2),
                        op: Op::ConstString("dropped_point".into()),
                    },
                    Instruction {
                        result: v_call,
                        ty: TypeId(0),
                        op: Op::Call {
                            callee: "println".into(),
                            args: vec![v_drop_str],
                        },
                    },
                ],
                terminator: Terminator::ReturnVoid,
            }],
            target: Default::default(),
            gpu_config: None,
        };

        let main_fn = MirFunction {
            name: "main".into(),
            generics: vec![],
            params: vec![],
            return_ty: i32_ty(),
            entry: b0,
            blocks: vec![BasicBlock {
                id: b0,
                instructions: vec![
                    Instruction {
                        result: ValueId(0),
                        ty: i32_ty(),
                        op: Op::ConstInt(10),
                    },
                    Instruction {
                        result: ValueId(1),
                        ty: i32_ty(),
                        op: Op::ConstInt(20),
                    },
                    Instruction {
                        result: ValueId(2),
                        ty: point_ty,
                        op: Op::StructConstruct {
                            name: "Point".into(),
                            fields: vec![("x".into(), ValueId(0)), ("y".into(), ValueId(1))],
                        },
                    },
                    Instruction {
                        result: ValueId(3),
                        ty: TypeId(0),
                        op: Op::StackDrop { value: ValueId(2) },
                    },
                    Instruction {
                        result: ValueId(4),
                        ty: i32_ty(),
                        op: Op::ConstInt(0),
                    },
                ],
                terminator: Terminator::Return(ValueId(4)),
            }],
            target: Default::default(),
            gpu_config: None,
        };

        let mut struct_layouts = HashMap::new();
        struct_layouts.insert(
            "Point".into(),
            StructLayout {
                name: "Point".into(),
                fields: vec!["x".into(), "y".into()],
            },
        );

        let module = MirModule {
            functions: vec![drop_fn, main_fn],
            struct_layouts,
            enum_layouts: HashMap::new(),
        };

        let compiled_res = CompiledJitModule::compile(&module, JitOptions::default());
        assert!(compiled_res.is_ok(), "JIT compilation should succeed");
        let Ok(compiled) = compiled_res else { return };

        let (res, output) = with_captured_output(|| compiled.run_function("main", &[]));
        assert_eq!(res, Ok(JitValue::Int(0)));
        assert!(
            output.contains("dropped_point"),
            "captured output should contain dropped_point from custom destructor, got: {:?}",
            output
        );
    }
}

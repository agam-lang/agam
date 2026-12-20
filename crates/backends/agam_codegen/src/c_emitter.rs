//! C code emitter — translates MIR into C source code.
//!
//! The generated C code can be compiled with any standard C compiler
//! to produce native binaries. This is the simplest path to running
//! Agam programs natively without requiring LLVM bindings.

use agam_mir::ir::*;
use agam_sema::types::{FloatSize, Type, builtin_type_by_id};
use std::collections::{HashMap, HashSet};
use std::fmt::Write;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CType {
    Int,
    Float,
    Bool,
    Str,
    OpaquePtr,
    Tensor,
    DataFrame,
    Enum,
    Struct,
}

impl CType {
    fn name(self) -> &'static str {
        match self {
            CType::Int => "agam_int",
            CType::Float => "agam_float",
            CType::Bool => "agam_bool",
            CType::Str => "agam_str",
            CType::OpaquePtr => "void*",
            CType::Tensor => "AgamTensor*",
            CType::DataFrame => "AgamDataFrame*",
            CType::Enum => "AgamEnum",
            CType::Struct => "AgamStruct",
        }
    }

    fn default_value(self) -> &'static str {
        match self {
            CType::Int => "0",
            CType::Float => "0.0",
            CType::Bool => "0",
            CType::Str => "NULL",
            CType::OpaquePtr | CType::Tensor | CType::DataFrame => "NULL",
            CType::Enum => "{0}",
            CType::Struct => "{0}",
        }
    }
}

#[derive(Clone, Copy)]
struct BuiltinSig {
    return_ty: CType,
}

struct FunctionLayout {
    params: Vec<CType>,
    return_ty: CType,
    value_types: HashMap<ValueId, CType>,
    local_types: HashMap<String, CType>,
    value_struct_names: HashMap<ValueId, String>,
    local_struct_names: HashMap<String, String>,
}

fn analyze_module(module: &MirModule) -> HashMap<String, FunctionLayout> {
    let mut return_types: HashMap<String, CType> = module
        .functions
        .iter()
        .map(|func| {
            (
                func.name.clone(),
                infer_ctype_from_type_id(func.return_ty).unwrap_or(CType::Int),
            )
        })
        .collect();

    let mut layouts = HashMap::new();

    loop {
        let mut changed = false;

        for func in &module.functions {
            let layout = analyze_function(func, &return_types);
            let prev = return_types.insert(func.name.clone(), layout.return_ty);
            changed |= prev != Some(layout.return_ty);
            layouts.insert(func.name.clone(), layout);
        }

        if !changed {
            break;
        }
    }

    layouts
}

fn analyze_function(func: &MirFunction, return_types: &HashMap<String, CType>) -> FunctionLayout {
    let mut layout = FunctionLayout {
        params: func
            .params
            .iter()
            .map(|param| infer_ctype_from_type_id(param.ty).unwrap_or(CType::Int))
            .collect(),
        return_ty: infer_ctype_from_type_id(func.return_ty).unwrap_or(CType::Int),
        value_types: HashMap::new(),
        local_types: HashMap::new(),
        value_struct_names: HashMap::new(),
        local_struct_names: HashMap::new(),
    };

    for block in &func.blocks {
        for instr in &block.instructions {
            match &instr.op {
                Op::GetField { object, .. } => {
                    layout.value_types.insert(*object, CType::Struct);
                    for prior_block in &func.blocks {
                        for prior_instr in &prior_block.instructions {
                            if prior_instr.result == *object
                                && let Op::LoadLocal(name) = &prior_instr.op
                            {
                                layout.local_types.insert(name.clone(), CType::Struct);
                                for (index, param) in func.params.iter().enumerate() {
                                    if &param.name == name
                                        && let Some(p) = layout.params.get_mut(index)
                                    {
                                        *p = CType::Struct;
                                    }
                                }
                            }
                        }
                    }
                    for (index, param) in func.params.iter().enumerate() {
                        if param.value == *object
                            && let Some(p) = layout.params.get_mut(index)
                        {
                            *p = CType::Struct;
                        }
                    }
                }
                Op::EnumTag(obj) | Op::EnumPayload { value: obj, .. } => {
                    layout.value_types.insert(*obj, CType::Enum);
                    for prior_block in &func.blocks {
                        for prior_instr in &prior_block.instructions {
                            if prior_instr.result == *obj
                                && let Op::LoadLocal(name) = &prior_instr.op
                            {
                                layout.local_types.insert(name.clone(), CType::Enum);
                                for (index, param) in func.params.iter().enumerate() {
                                    if &param.name == name
                                        && let Some(p) = layout.params.get_mut(index)
                                    {
                                        *p = CType::Enum;
                                    }
                                }
                            }
                        }
                    }
                    for (index, param) in func.params.iter().enumerate() {
                        if param.value == *obj
                            && let Some(p) = layout.params.get_mut(index)
                        {
                            *p = CType::Enum;
                        }
                    }
                }
                Op::StructConstruct { name, .. } => {
                    layout.value_types.insert(instr.result, CType::Struct);
                    layout.value_struct_names.insert(instr.result, name.clone());
                }
                Op::Alloca { name, .. } | Op::ArcAlloc { name, .. } => {
                    layout.local_struct_names.insert(name.clone(), name.clone());
                    layout.value_struct_names.insert(instr.result, name.clone());
                }
                Op::EnumConstruct { .. } => {
                    layout.value_types.insert(instr.result, CType::Enum);
                }
                Op::StoreLocal { name, value } => {
                    if let Some(val_ty) = layout.value_types.get(value).copied() {
                        layout.local_types.insert(name.clone(), val_ty);
                    }
                    if let Some(sname) = layout.value_struct_names.get(value).cloned() {
                        layout.local_struct_names.insert(name.clone(), sname);
                    }
                }
                Op::LoadLocal(name) => {
                    if let Some(sname) = layout.local_struct_names.get(name).cloned() {
                        layout.value_struct_names.insert(instr.result, sname);
                    }
                }
                Op::Copy(src) => {
                    if let Some(sname) = layout.value_struct_names.get(src).cloned() {
                        layout.value_struct_names.insert(instr.result, sname);
                    }
                }
                _ => {}
            }
        }
    }

    for (index, param) in func.params.iter().enumerate() {
        let ty = layout.params.get(index).copied().unwrap_or(CType::Int);
        layout.value_types.insert(param.value, ty);
        layout.local_types.insert(param.name.clone(), ty);
    }

    for block in &func.blocks {
        for instr in &block.instructions {
            let inferred = match &instr.op {
                Op::ConstInt(_) => CType::Int,
                Op::ConstFloat(_) => CType::Float,
                Op::ConstBool(_) => CType::Bool,
                Op::ConstString(_) => CType::Str,
                Op::Unit => CType::Int,
                Op::Copy(value) => value_type(&layout, *value),
                Op::BinOp { op, left, right } => {
                    infer_binop_type(*op, value_type(&layout, *left), value_type(&layout, *right))
                }
                Op::UnOp { op, operand } => infer_unop_type(*op, value_type(&layout, *operand)),
                Op::Call { callee, .. } => {
                    if is_print_builtin(callee) {
                        CType::Int
                    } else if let Some(sig) = builtin_signature(callee) {
                        sig.return_ty
                    } else {
                        return_types.get(callee).copied().unwrap_or(CType::Int)
                    }
                }
                Op::LoadLocal(name) => layout
                    .local_types
                    .get(name)
                    .copied()
                    .or_else(|| infer_ctype_from_type_id(instr.ty))
                    .unwrap_or(CType::Int),
                Op::StoreLocal { name, value } => {
                    let value_ty = value_type(&layout, *value);
                    let ty = if matches!(value_ty, CType::Enum | CType::Struct | CType::OpaquePtr) {
                        value_ty
                    } else {
                        layout
                            .local_types
                            .get(name)
                            .copied()
                            .or_else(|| infer_ctype_from_type_id(instr.ty))
                            .unwrap_or(value_ty)
                    };
                    layout.local_types.insert(name.clone(), ty);
                    ty
                }
                Op::StoreIndex { value, .. } => value_type(&layout, *value),
                Op::Alloca { name, ty } | Op::ArcAlloc { name, ty } => {
                    let ty = layout
                        .local_types
                        .get(name)
                        .copied()
                        .or_else(|| infer_ctype_from_type_id(*ty))
                        .unwrap_or(CType::Int);
                    layout.local_types.insert(name.clone(), ty);
                    ty
                }
                Op::ArcRetain { value } => value_type(&layout, *value),
                Op::ArcRelease { .. } => CType::Int,
                Op::StackDrop { .. } => CType::Int,
                Op::ArrayAlloc { .. } | Op::EnsureUnique { .. } => CType::OpaquePtr,
                Op::ArrayLen { .. } | Op::BoundsCheck { .. } => CType::Int,
                Op::GetField { object, .. } => value_type(&layout, *object),
                Op::GetIndex { object, .. } => infer_ctype_from_type_id(instr.ty)
                    .unwrap_or_else(|| value_type(&layout, *object)),
                Op::Phi(entries) => entries
                    .iter()
                    .map(|(_, value)| value_type(&layout, *value))
                    .reduce(merge_type)
                    .unwrap_or(CType::Int),
                Op::Cast { target_ty, value } => infer_ctype_from_type_id(*target_ty)
                    .unwrap_or_else(|| value_type(&layout, *value)),
                Op::EffectPerform {
                    effect, operation, ..
                } => infer_effect_return_type(effect, operation),
                Op::HandleWith { .. } => CType::Int,
                Op::GpuKernelLaunch { .. } => CType::Int,
                Op::GpuSharedAlloc { .. } => CType::Int,
                Op::GpuIntrinsic { .. } => CType::Int,
                Op::InlineAsm { .. } => CType::Int,
                Op::Syscall { .. } => CType::Int,
                Op::EnumConstruct { .. } => CType::Enum,
                Op::EnumPayload { .. } => infer_ctype_from_type_id(instr.ty).unwrap_or(CType::Int),
                Op::EnumTag(_) => CType::Int,
                Op::StructConstruct { .. } => CType::Struct,
            };

            layout.value_types.insert(instr.result, inferred);
        }
    }

    let mut return_values = Vec::new();
    for block in &func.blocks {
        if let Terminator::Return(value) = &block.terminator {
            return_values.push(value_type(&layout, *value));
        }
    }
    if !return_values.is_empty() {
        layout.return_ty = return_values
            .into_iter()
            .reduce(merge_type)
            .unwrap_or(layout.return_ty);
    }

    layout
}

fn infer_ctype_from_type_id(type_id: agam_sema::symbol::TypeId) -> Option<CType> {
    if let Some(builtin) = builtin_type_by_id(type_id) {
        match builtin {
            Type::Bool => Some(CType::Bool),
            Type::Str => Some(CType::Str),
            Type::Float(FloatSize::F32 | FloatSize::F64) => Some(CType::Float),
            Type::Int(_) | Type::UInt(_) => Some(CType::Int),
            Type::Ref { .. } | Type::Ptr { .. } | Type::Slice(_) | Type::Array { .. } => {
                Some(CType::OpaquePtr)
            }
            _ => None,
        }
    } else {
        None
    }
}

fn builtin_signature(name: &str) -> Option<BuiltinSig> {
    match name {
        "argc" => Some(BuiltinSig {
            return_ty: CType::Int,
        }),
        "argv" => Some(BuiltinSig {
            return_ty: CType::Str,
        }),
        "parse_int" => Some(BuiltinSig {
            return_ty: CType::Int,
        }),
        "clock" => Some(BuiltinSig {
            return_ty: CType::Float,
        }),
        "gpu_malloc" => Some(BuiltinSig {
            return_ty: CType::OpaquePtr,
        }),
        "gpu_free" | "gpu_memcpy_to_device" | "gpu_memcpy_to_host" => Some(BuiltinSig {
            return_ty: CType::Int,
        }),
        "adam" => Some(BuiltinSig {
            return_ty: CType::Float,
        }),
        "dataframe_build_sin" => Some(BuiltinSig {
            return_ty: CType::DataFrame,
        }),
        "dataframe_filter_gt" => Some(BuiltinSig {
            return_ty: CType::DataFrame,
        }),
        "dataframe_sort" => Some(BuiltinSig {
            return_ty: CType::DataFrame,
        }),
        "dataframe_group_by" => Some(BuiltinSig {
            return_ty: CType::DataFrame,
        }),
        "dataframe_mean" => Some(BuiltinSig {
            return_ty: CType::Float,
        }),
        "dataframe_free" => Some(BuiltinSig {
            return_ty: CType::Int,
        }),
        "tensor_fill_rand" => Some(BuiltinSig {
            return_ty: CType::Tensor,
        }),
        "dense_layer" => Some(BuiltinSig {
            return_ty: CType::Tensor,
        }),
        "conv2d" => Some(BuiltinSig {
            return_ty: CType::Tensor,
        }),
        "tensor_checksum" => Some(BuiltinSig {
            return_ty: CType::Float,
        }),
        "tensor_free" => Some(BuiltinSig {
            return_ty: CType::Int,
        }),
        _ => None,
    }
}

fn is_print_builtin(name: &str) -> bool {
    matches!(name, "print" | "println" | "print_int" | "print_str")
}

fn has_runtime_prelude_definition(name: &str) -> bool {
    is_print_builtin(name)
        || name == "len"
        || builtin_signature(name).is_some()
        || is_effect_prelude_function(name)
}

/// Return true if `name` is an effect dispatch function emitted in the prelude.
fn is_effect_prelude_function(name: &str) -> bool {
    name.starts_with("agam_effect_")
}

/// Infer the C return type for a specific effect operation.
fn infer_effect_return_type(effect: &str, operation: &str) -> CType {
    match (effect, operation) {
        // FileSystem returns
        ("FileSystem", "exists" | "is_file" | "is_dir") => CType::Bool,
        ("FileSystem", "read_to_string") => CType::Str,
        ("FileSystem", "read_lines") => CType::Str, // simplified: returns joined string
        ("FileSystem", "list_dir") => CType::Str,   // simplified: returns joined string
        ("FileSystem", "create_dir_all" | "write_string" | "append_string") => CType::Int,
        // Console returns
        ("Console", "read_line") => CType::Str,
        ("Console", "print" | "println" | "eprint" | "eprintln") => CType::Int,
        _ => CType::Int,
    }
}

/// Map an effect+operation pair to its emitted C function name.
fn effect_c_function_name(effect: &str, operation: &str) -> String {
    format!("agam_effect_{}_{}", effect, operation)
}

fn infer_binop_type(op: MirBinOp, left: CType, right: CType) -> CType {
    match op {
        MirBinOp::Eq
        | MirBinOp::NotEq
        | MirBinOp::Lt
        | MirBinOp::LtEq
        | MirBinOp::Gt
        | MirBinOp::GtEq
        | MirBinOp::And
        | MirBinOp::Or => CType::Bool,
        MirBinOp::Add if left == CType::Str || right == CType::Str => CType::Str,
        _ if left == CType::OpaquePtr || right == CType::OpaquePtr => CType::OpaquePtr,
        _ if left == CType::DataFrame || right == CType::DataFrame => CType::DataFrame,
        _ if left == CType::Tensor || right == CType::Tensor => CType::Tensor,
        _ if left == CType::Float || right == CType::Float => CType::Float,
        _ => CType::Int,
    }
}

fn infer_unop_type(op: MirUnOp, operand: CType) -> CType {
    match op {
        MirUnOp::Not => CType::Bool,
        MirUnOp::Neg if operand == CType::Float => CType::Float,
        _ => CType::Int,
    }
}

fn merge_type(left: CType, right: CType) -> CType {
    if left == right {
        left
    } else if left == CType::Enum || right == CType::Enum {
        CType::Enum
    } else if left == CType::Struct || right == CType::Struct {
        CType::Struct
    } else if left == CType::OpaquePtr || right == CType::OpaquePtr {
        CType::OpaquePtr
    } else if left == CType::DataFrame || right == CType::DataFrame {
        CType::DataFrame
    } else if left == CType::Tensor || right == CType::Tensor {
        CType::Tensor
    } else if left == CType::Str || right == CType::Str {
        CType::Str
    } else if left == CType::Float || right == CType::Float {
        CType::Float
    } else if left == CType::Bool || right == CType::Bool {
        CType::Bool
    } else {
        CType::Int
    }
}

fn value_type(layout: &FunctionLayout, value: ValueId) -> CType {
    layout
        .value_types
        .get(&value)
        .copied()
        .unwrap_or(CType::Int)
}

fn enum_payload_field(ty: CType) -> &'static str {
    match ty {
        CType::Int => "int_value",
        CType::Float => "float_value",
        CType::Bool => "bool_value",
        CType::Str => "str_value",
        CType::OpaquePtr | CType::Tensor | CType::DataFrame | CType::Enum | CType::Struct => {
            "ptr_value"
        }
    }
}

fn emit_common_prelude(out: &mut String) {
    out.push_str(include_str!("../runtime/common_prelude.c"));
}

fn emit_dataframe_prelude(out: &mut String) {
    out.push_str(include_str!("../runtime/dataframe_prelude.c"));
}

fn emit_tensor_prelude(out: &mut String) {
    out.push_str(include_str!("../runtime/tensor_prelude.c"));
}

fn emit_gpu_host_prelude(out: &mut String) {
    out.push_str(
        r#"/* ── Agam GPU Host Runtime ─────────────────── */
void* agam_gpu_malloc(agam_int size_bytes) {
  if (size_bytes <= 0) {
    return NULL;
  }
  return malloc((size_t)size_bytes);
}

agam_int agam_gpu_free(void* ptr) {
  free(ptr);
  return 0;
}

agam_int agam_gpu_memcpy_to_device(void* device_dst, void* host_src, agam_int size_bytes) {
  if (!device_dst || !host_src || size_bytes < 0) {
    return -1;
  }
  memcpy(device_dst, host_src, (size_t)size_bytes);
  return 0;
}

agam_int agam_gpu_memcpy_to_host(void* host_dst, void* device_src, agam_int size_bytes) {
  if (!host_dst || !device_src || size_bytes < 0) {
    return -1;
  }
  memcpy(host_dst, device_src, (size_t)size_bytes);
  return 0;
}

"#,
    );
}

fn emit_effect_prelude(out: &mut String) {
    out.push_str(include_str!("../runtime/effect_prelude.c"));
}

fn emit_runtime_prelude(out: &mut String, module: &MirModule) {
    use agam_sema::target::TargetProfile;

    // Determine if any function targets IoT (most restrictive)
    let has_iot = module
        .functions
        .iter()
        .any(|f| f.target == TargetProfile::Iot);
    let has_hpc = module
        .functions
        .iter()
        .any(|f| f.target == TargetProfile::Hpc);

    emit_common_prelude(out);

    if has_hpc {
        out.push_str("/* ── HPC Target: aggressive vectorization preferred ── */\n");
        out.push_str("#ifndef AGAM_HPC\n#define AGAM_HPC 1\n#endif\n\n");
    }

    if has_iot {
        out.push_str("/* ── IoT Target: no heap, no stdlib, no effects ── */\n");
        out.push_str("#ifndef AGAM_NO_HEAP\n#define AGAM_NO_HEAP 1\n#endif\n\n");
    } else {
        // Only emit heavy preludes when not targeting IoT
        emit_gpu_host_prelude(out);
        emit_dataframe_prelude(out);
        emit_tensor_prelude(out);
        emit_effect_prelude(out);
    }
    out.push('\n');
}

fn module_max_enum_payload(module: &MirModule) -> usize {
    let mut max_payload = 8usize;
    for func in &module.functions {
        for block in &func.blocks {
            for instr in &block.instructions {
                match &instr.op {
                    Op::EnumConstruct { payload, .. } => {
                        max_payload = max_payload.max(payload.len());
                    }
                    Op::EnumPayload { field_index, .. } => {
                        max_payload = max_payload.max((*field_index as usize) + 1);
                    }
                    _ => {}
                }
            }
        }
    }
    max_payload
}

fn module_max_struct_fields(module: &MirModule) -> usize {
    let mut max_fields = 8usize;
    for layout in module.struct_layouts.values() {
        max_fields = max_fields.max(layout.fields.len());
    }
    for func in &module.functions {
        for block in &func.blocks {
            for instr in &block.instructions {
                if let Op::StructConstruct { fields, .. } = &instr.op {
                    max_fields = max_fields.max(fields.len());
                }
            }
        }
    }
    max_fields
}

/// Emit a complete MIR module as C source code.
pub fn emit_c(module: &MirModule) -> String {
    let layouts = analyze_module(module);
    let mut output = String::new();

    // Header
    let _ = writeln!(output, "/* Generated by agamc — Agam Compiler */");
    let _ = writeln!(output, "#include <stdio.h>");
    let _ = writeln!(output, "#include <stdlib.h>");
    let _ = writeln!(output, "#include <string.h>");
    let _ = writeln!(output, "#include <stdint.h>");
    let _ = writeln!(output, "#include <math.h>");
    let _ = writeln!(output, "#include <time.h>");
    let _ = writeln!(
        output,
        "#if defined(__unix__) || defined(__APPLE__)\n#include <unistd.h>\n#include <sys/syscall.h>\n#endif"
    );
    let _ = writeln!(output);

    // Type aliases
    let max_enum_payload = module_max_enum_payload(module);
    let max_struct_fields = module_max_struct_fields(module);
    let _ = writeln!(output, "typedef int64_t agam_int;");
    let _ = writeln!(output, "typedef double agam_float;");
    let _ = writeln!(output, "typedef int agam_bool;");
    let _ = writeln!(output, "typedef const char* agam_str;");
    let _ = writeln!(output, "typedef union {{");
    let _ = writeln!(output, "  agam_int int_value;");
    let _ = writeln!(output, "  agam_float float_value;");
    let _ = writeln!(output, "  agam_bool bool_value;");
    let _ = writeln!(output, "  agam_str str_value;");
    let _ = writeln!(output, "  void* ptr_value;");
    let _ = writeln!(output, "}} AgamEnumPayload;");
    let _ = writeln!(output, "typedef struct {{");
    let _ = writeln!(output, "  int32_t tag;");
    let _ = writeln!(output, "  AgamEnumPayload payload[{}];", max_enum_payload);
    let _ = writeln!(output, "}} AgamEnum;");
    let _ = writeln!(output, "typedef struct {{");
    let _ = writeln!(output, "  AgamEnumPayload fields[{}];", max_struct_fields);
    let _ = writeln!(output, "}} AgamStruct;");
    let _ = writeln!(output);

    emit_runtime_prelude(&mut output, module);

    // Collect all unknown function calls and generate stub declarations
    let mut unknown_funcs: HashSet<String> = HashSet::new();
    for func in &module.functions {
        let layout = layouts.get(&func.name).expect("missing function layout");
        for block in &func.blocks {
            for instr in &block.instructions {
                if let Op::Call { callee, args } = &instr.op {
                    let mangled = mangle_name(callee);
                    if !has_runtime_prelude_definition(callee)
                        && !module
                            .functions
                            .iter()
                            .any(|f| mangle_name(&f.name) == mangled)
                    {
                        let ret_ty = value_type(layout, instr.result).name();
                        unknown_funcs.insert(format!(
                            "{} {}({});",
                            ret_ty,
                            mangled,
                            args.iter()
                                .enumerate()
                                .map(|(i, arg)| format!(
                                    "{} __a{}",
                                    value_type(layout, *arg).name(),
                                    i
                                ))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ));
                    }
                }
            }
        }
    }
    if !unknown_funcs.is_empty() {
        let _ = writeln!(output, "/* ── External function stubs ── */");
        for stub in &unknown_funcs {
            let _ = writeln!(output, "{}", stub);
        }
        let _ = writeln!(output);
    }

    // Forward declarations
    for func in &module.functions {
        let layout = layouts.get(&func.name).expect("missing function layout");
        if func.name == "main" {
            let _ = writeln!(output, "int main(int argc, char** argv);");
        } else {
            let _ = write!(
                output,
                "{} {}(",
                layout.return_ty.name(),
                mangle_name(&func.name)
            );
            for (i, _) in func.params.iter().enumerate() {
                if i > 0 {
                    let _ = write!(output, ", ");
                }
                let param_ty = layout.params.get(i).copied().unwrap_or(CType::Int);
                let _ = write!(output, "{} __p{}", param_ty.name(), i);
            }
            let _ = writeln!(output, ");");
        }
    }
    let _ = writeln!(output);

    let user_functions: HashSet<String> = module.functions.iter().map(|f| f.name.clone()).collect();

    // Function definitions
    for func in &module.functions {
        let layout = layouts.get(&func.name).expect("missing function layout");
        emit_function(
            &mut output,
            func,
            layout,
            &module.struct_layouts,
            &user_functions,
        );
        let _ = writeln!(output);
    }

    output
}

fn emit_function(
    out: &mut String,
    func: &MirFunction,
    layout: &FunctionLayout,
    struct_layouts: &std::collections::HashMap<String, StructLayout>,
    user_functions: &HashSet<String>,
) {
    // Function signature
    if func.name == "main" {
        let _ = writeln!(out, "int main(int argc, char** argv) {{");
    } else {
        let _ = write!(
            out,
            "{} {}(",
            layout.return_ty.name(),
            mangle_name(&func.name)
        );
        for (i, _param) in func.params.iter().enumerate() {
            if i > 0 {
                let _ = write!(out, ", ");
            }
            let param_ty = layout.params.get(i).copied().unwrap_or(CType::Int);
            let _ = write!(out, "{} __p{}", param_ty.name(), i);
        }
        let _ = writeln!(out, ") {{");
    }

    // Emit parameter → local aliases
    if func.name == "main" {
        let _ = writeln!(out, "  agam_runtime_argc = (agam_int)argc;");
        let _ = writeln!(out, "  agam_runtime_argv = argv;");
    }
    for (i, param) in func.params.iter().enumerate() {
        let param_ty = layout.params.get(i).copied().unwrap_or(CType::Int);
        let _ = writeln!(
            out,
            "  {} {} = __p{};",
            param_ty.name(),
            mangle_local(&param.name),
            i
        );
    }

    // Declare locals that are written via StoreLocal without an explicit Alloca/ArcAlloc
    // (e.g. implicit declarations in @lang.base).
    let mut declared_locals: HashSet<String> = func.params.iter().map(|p| p.name.clone()).collect();
    for block in &func.blocks {
        for instr in &block.instructions {
            if let Op::Alloca { name, .. } | Op::ArcAlloc { name, .. } = &instr.op {
                declared_locals.insert(name.clone());
            }
        }
    }
    let mut extra_locals: Vec<&String> = layout
        .local_types
        .keys()
        .filter(|name| !declared_locals.contains(*name))
        .collect();
    extra_locals.sort();
    for name in extra_locals {
        let local_ty = layout.local_types.get(name).copied().unwrap_or(CType::Int);
        let _ = writeln!(
            out,
            "  {} {} = {};",
            local_ty.name(),
            mangle_local(name),
            local_ty.default_value()
        );
    }

    // Emit all basic blocks
    for block in &func.blocks {
        emit_block(
            out,
            block,
            layout,
            func.name == "main",
            struct_layouts,
            user_functions,
        );
    }

    let _ = writeln!(out, "}}");
}

fn emit_block(
    out: &mut String,
    block: &BasicBlock,
    layout: &FunctionLayout,
    is_main: bool,
    struct_layouts: &std::collections::HashMap<String, StructLayout>,
    user_functions: &HashSet<String>,
) {
    let _ = writeln!(out, "block_{}:", block.id.0);

    for instr in &block.instructions {
        emit_instruction(out, instr, layout, struct_layouts, user_functions);
    }

    emit_terminator(out, &block.terminator, layout, is_main);
}

fn emit_instruction(
    out: &mut String,
    instr: &Instruction,
    layout: &FunctionLayout,
    struct_layouts: &std::collections::HashMap<String, StructLayout>,
    user_functions: &HashSet<String>,
) {
    let v = format!("__v{}", instr.result.0);
    let result_ty = value_type(layout, instr.result);

    match &instr.op {
        Op::ConstInt(val) => {
            if *val == i64::MIN {
                let _ = writeln!(
                    out,
                    "  {} {} = (-9223372036854775807LL - 1);",
                    result_ty.name(),
                    v
                );
            } else {
                let _ = writeln!(out, "  {} {} = {};", result_ty.name(), v, val);
            }
        }
        Op::ConstFloat(val) => {
            let lit = if val.is_nan() {
                "(0.0 / 0.0)".to_string()
            } else if val.is_infinite() {
                if *val < 0.0 {
                    "(-1.0 / 0.0)".to_string()
                } else {
                    "(1.0 / 0.0)".to_string()
                }
            } else if *val == 0.0 && val.is_sign_negative() {
                "(-0.0)".to_string()
            } else {
                let s = format!("{val}");
                if s.contains('.') || s.contains('e') || s.contains('E') {
                    s
                } else {
                    format!("{s}.0")
                }
            };
            let _ = writeln!(out, "  {} {} = {};", result_ty.name(), v, lit);
        }
        Op::ConstBool(val) => {
            let _ = writeln!(
                out,
                "  {} {} = {};",
                result_ty.name(),
                v,
                if *val { 1 } else { 0 }
            );
        }
        Op::ConstString(val) => {
            let _ = writeln!(
                out,
                "  {} {} = \"{}\";",
                result_ty.name(),
                v,
                escape_c_string(val)
            );
        }
        Op::Unit => {
            let _ = writeln!(
                out,
                "  {} {} = {}; /* unit */",
                result_ty.name(),
                v,
                result_ty.default_value()
            );
        }
        Op::BinOp { op, left, right } => {
            if *op == MirBinOp::Add && result_ty == CType::Str {
                let _ = writeln!(
                    out,
                    "  {} {} = agam_str_concat((agam_str)__v{}, (agam_str)__v{});",
                    result_ty.name(),
                    v,
                    left.0,
                    right.0
                );
            } else {
                let op_str = binop_to_c(*op);
                let _ = writeln!(
                    out,
                    "  {} {} = __v{} {} __v{};",
                    result_ty.name(),
                    v,
                    left.0,
                    op_str,
                    right.0
                );
            }
        }
        Op::UnOp { op, operand } => {
            let op_str = unop_to_c(*op);
            let _ = writeln!(
                out,
                "  {} {} = {}__v{};",
                result_ty.name(),
                v,
                op_str,
                operand.0
            );
        }
        Op::Call { callee, args } => {
            if is_print_builtin(callee) {
                if args.is_empty() {
                    let _ = writeln!(out, "  printf(\"\\n\");");
                } else {
                    for (i, arg) in args.iter().enumerate() {
                        if i > 0 {
                            let _ = writeln!(out, "  printf(\" \");");
                        }
                        emit_print_value(out, *arg, value_type(layout, *arg));
                    }
                    if callee == "println" || callee == "print_str" {
                        let _ = writeln!(out, "  printf(\"\\n\");");
                    } else if callee == "print" || callee == "print_int" {
                        let _ = writeln!(out, "  printf(\"\\n\");"); // always append newline for benchmarking clarify
                    }
                }
                let _ = writeln!(out, "  {} {} = 0;", result_ty.name(), v);
            } else if callee == "len" && args.len() == 1 {
                let _ = writeln!(
                    out,
                    "  {} {} = agam_str_len((agam_str)__v{});",
                    result_ty.name(),
                    v,
                    args[0].0
                );
            } else {
                let arg_strs: Vec<String> = args.iter().map(|a| format!("__v{}", a.0)).collect();
                let _ = writeln!(
                    out,
                    "  {} {} = {}({});",
                    result_ty.name(),
                    v,
                    mangle_name(callee),
                    arg_strs.join(", ")
                );
            }
        }
        Op::Copy(value) => {
            let _ = writeln!(out, "  {} {} = __v{};", result_ty.name(), v, value.0);
        }
        Op::LoadLocal(name) => {
            let _ = writeln!(
                out,
                "  {} {} = {};",
                result_ty.name(),
                v,
                mangle_local(name)
            );
        }
        Op::StoreLocal { name, value } => {
            let local_ty = layout.local_types.get(name).copied().unwrap_or(CType::Int);
            if local_ty == CType::OpaquePtr {
                let _ = writeln!(out, "  {} = (void*)__v{};", mangle_local(name), value.0);
            } else {
                let _ = writeln!(out, "  {} = __v{};", mangle_local(name), value.0);
            }
            let _ = writeln!(out, "  {} {} = __v{};", result_ty.name(), v, value.0);
        }
        Op::StoreIndex {
            object,
            index,
            value,
        } => {
            if value_type(layout, *object) == CType::OpaquePtr {
                if value_type(layout, *value) == CType::Float {
                    let _ = writeln!(
                        out,
                        "  {{ double _fval = (double)__v{}; memcpy(&((AgamArray*)__v{})->data[(size_t)__v{} * (size_t)((AgamArray*)__v{})->elem_size], &_fval, sizeof(double)); }}",
                        value.0, object.0, index.0, object.0
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "  {{ int64_t _ival = (int64_t)__v{}; memcpy(&((AgamArray*)__v{})->data[(size_t)__v{} * (size_t)((AgamArray*)__v{})->elem_size], &_ival, (size_t)((AgamArray*)__v{})->elem_size); }}",
                        value.0, object.0, index.0, object.0, object.0
                    );
                }
            } else {
                let _ = writeln!(
                    out,
                    "  ((agam_int*)__v{})[__v{}] = (agam_int)__v{};",
                    object.0, index.0, value.0
                );
            }
            let _ = writeln!(out, "  {} {} = __v{};", result_ty.name(), v, value.0);
        }
        Op::Alloca { name, .. } | Op::ArcAlloc { name, .. } => {
            let local_ty = layout.local_types.get(name).copied().unwrap_or(CType::Int);
            let _ = writeln!(
                out,
                "  {} {} = {};",
                local_ty.name(),
                mangle_local(name),
                local_ty.default_value()
            );
            let _ = writeln!(
                out,
                "  {} {} = {};",
                result_ty.name(),
                v,
                result_ty.default_value()
            );
        }
        Op::ArcRetain { value } => {
            if value_type(layout, *value) == CType::OpaquePtr {
                let _ = writeln!(
                    out,
                    "  {} {} = agam_array_retain((void*)__v{});",
                    result_ty.name(),
                    v,
                    value.0
                );
            } else {
                let _ = writeln!(out, "  {} {} = __v{};", result_ty.name(), v, value.0);
            }
        }
        Op::ArcRelease { .. } => {
            let _ = writeln!(
                out,
                "  {} {} = {};",
                result_ty.name(),
                v,
                result_ty.default_value()
            );
        }
        Op::StackDrop { value } => {
            let val_ty = layout.value_types.get(value).copied().unwrap_or(CType::Int);
            if val_ty == CType::Str {
                let _ = writeln!(out, "  if (__v{}) free((void*)__v{});", value.0, value.0);
            } else if val_ty == CType::Struct || layout.value_struct_names.contains_key(value) {
                let sname = layout.value_struct_names.get(value).cloned();
                let drop_hook = sname.as_ref().and_then(|name| {
                    let hook1 = format!("__agam_drop_{}", name);
                    let hook2 = format!("drop_{}", name);
                    if user_functions.contains(&hook1) {
                        Some(hook1)
                    } else if user_functions.contains(&hook2) {
                        Some(hook2)
                    } else {
                        None
                    }
                });
                if let Some(drop_fn) = drop_hook {
                    let _ = writeln!(out, "  {}(__v{});", mangle_name(&drop_fn), value.0);
                }
            }
            let _ = writeln!(
                out,
                "  {} {} = {};",
                result_ty.name(),
                v,
                result_ty.default_value()
            );
        }
        Op::GetField { object, field } => {
            // Resolve field name to index via struct_layouts.
            let field_index = struct_layouts
                .values()
                .find_map(|layout| layout.fields.iter().position(|f| f == field))
                .unwrap_or(0);
            let payload_field = enum_payload_field(result_ty);
            let _ = writeln!(
                out,
                "  {} {} = __v{}.fields[{}].{}; /* .{} */",
                result_ty.name(),
                v,
                object.0,
                field_index,
                payload_field,
                field
            );
        }
        Op::GetIndex { object, index } => {
            if value_type(layout, *object) == CType::OpaquePtr {
                if result_ty == CType::Float {
                    let _ = writeln!(out, "  agam_float {} = 0.0;", v);
                    let _ = writeln!(
                        out,
                        "  memcpy(&{}, &((AgamArray*)__v{})->data[(size_t)__v{} * (size_t)((AgamArray*)__v{})->elem_size], sizeof(double));",
                        v, object.0, index.0, object.0
                    );
                } else if result_ty == CType::Bool {
                    let _ = writeln!(
                        out,
                        "  bool {} = 0; {{ uint8_t _b = 0; memcpy(&_b, &((AgamArray*)__v{})->data[(size_t)__v{} * (size_t)((AgamArray*)__v{})->elem_size], 1); {} = (_b != 0); }}",
                        v, object.0, index.0, object.0, v
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "  {} {} = 0; {{ AgamArray* _a = (AgamArray*)__v{}; int64_t _itmp = 0; if (_a->elem_size == 4) {{ int32_t _t32 = 0; memcpy(&_t32, &_a->data[(size_t)__v{} * 4], 4); _itmp = (int64_t)_t32; }} else if (_a->elem_size == 1) {{ int8_t _t8 = 0; memcpy(&_t8, &_a->data[(size_t)__v{}], 1); _itmp = (int64_t)_t8; }} else if (_a->elem_size == 2) {{ int16_t _t16 = 0; memcpy(&_t16, &_a->data[(size_t)__v{} * 2], 2); _itmp = (int64_t)_t16; }} else {{ memcpy(&_itmp, &_a->data[(size_t)__v{} * 8], 8); }} {} = ({})_itmp; }}",
                        result_ty.name(),
                        v,
                        object.0,
                        index.0,
                        index.0,
                        index.0,
                        index.0,
                        v,
                        result_ty.name()
                    );
                }
            } else {
                let _ = writeln!(
                    out,
                    "  {} {} = ({})(((agam_int*)__v{})[__v{}]);",
                    result_ty.name(),
                    v,
                    result_ty.name(),
                    object.0,
                    index.0
                );
            }
        }
        Op::ArrayAlloc { elem_ty, len, cap } => {
            let elem_size = scalar_elem_byte_size(*elem_ty);
            let _ = writeln!(
                out,
                "  void* {} = agam_array_alloc((int64_t)__v{}, (int64_t)__v{}, {});",
                v, len.0, cap.0, elem_size
            );
        }
        Op::ArrayLen { object } => {
            let _ = writeln!(
                out,
                "  {} {} = (agam_int)agam_array_len((void*)__v{});",
                result_ty.name(),
                v,
                object.0
            );
        }
        Op::BoundsCheck { index, len } => {
            let _ = writeln!(
                out,
                "  if ((uint64_t)__v{} >= (uint64_t)__v{}) agam_bounds_panic((int64_t)__v{}, (int64_t)__v{});",
                index.0, len.0, index.0, len.0
            );
            let _ = writeln!(out, "  {} {} = 0;", result_ty.name(), v);
        }
        Op::EnsureUnique { object, .. } => {
            let _ = writeln!(
                out,
                "  void* {} = agam_array_ensure_unique((void*)__v{});",
                v, object.0
            );
        }
        Op::Phi(entries) => {
            let _ = writeln!(
                out,
                "  {} {} = {}; /* phi */",
                result_ty.name(),
                v,
                result_ty.default_value()
            );
            for (block, val) in entries {
                let _ = writeln!(out, "  /* phi: block_{} -> __v{} */", block.0, val.0);
            }
        }
        Op::Cast { value, .. } => {
            let src_ty = value_type(layout, *value);
            if result_ty == CType::Str && src_ty != CType::Str {
                let helper = match src_ty {
                    CType::Int => format!("agam_int_to_str((long long)__v{})", value.0),
                    CType::Float => format!("agam_float_to_str((double)__v{})", value.0),
                    CType::Bool => format!("agam_bool_to_str((int)__v{})", value.0),
                    _ => format!("(agam_str)__v{}", value.0),
                };
                let _ = writeln!(out, "  {} {} = {};", result_ty.name(), v, helper);
            } else {
                let _ = writeln!(
                    out,
                    "  {} {} = ({})__v{};",
                    result_ty.name(),
                    v,
                    result_ty.name(),
                    value.0
                );
            }
        }
        Op::EffectPerform {
            effect,
            operation,
            args,
        } => {
            let func_name = effect_c_function_name(effect, operation);
            let arg_strs: Vec<String> = args.iter().map(|a| format!("__v{}", a.0)).collect();
            let _ = writeln!(
                out,
                "  {} {} = {}({});",
                result_ty.name(),
                v,
                func_name,
                arg_strs.join(", ")
            );
        }
        Op::HandleWith {
            effect,
            handler,
            body,
        } => {
            let _ = writeln!(
                out,
                "  /* handle {} with {} — executing body block_{} */",
                effect, handler, body.0
            );
            let _ = writeln!(out, "  {} {} = 0;", result_ty.name(), v);
        }
        Op::GpuKernelLaunch {
            kernel_name,
            grid,
            block,
            shared_memory_bytes,
            args,
        } => {
            let arg_strs: Vec<String> = args.iter().map(|a| format!("__v{}", a.0)).collect();
            let _ = writeln!(
                out,
                "  /* GPU kernel launch: {}<<<__v{}, __v{}>>>({}, shared={}) */",
                kernel_name,
                grid.0,
                block.0,
                arg_strs.join(", "),
                shared_memory_bytes
            );
            let _ = writeln!(
                out,
                "  {} {} = 0; /* kernel launch result */",
                result_ty.name(),
                v
            );
        }
        Op::GpuSharedAlloc { element_abi, count } => {
            let _ = writeln!(
                out,
                "  {} {} = 0; /* GPU shared alloc {:?}[__v{}] lowers only through the NVPTX emitter */",
                result_ty.name(),
                v,
                element_abi,
                count.0
            );
        }
        Op::GpuIntrinsic { kind, args } => {
            let arg_strs: Vec<String> = args.iter().map(|a| format!("__v{}", a.0)).collect();
            let _ = writeln!(
                out,
                "  {} {} = 0; /* GPU intrinsic {:?}({}) */",
                result_ty.name(),
                v,
                kind,
                arg_strs.join(", ")
            );
        }
        Op::InlineAsm {
            asm_string,
            constraints,
            args,
        } => {
            let arg_strs: Vec<String> = args.iter().map(|a| format!("__v{}", a.0)).collect();
            let _ = writeln!(
                out,
                "  /* inline asm: \"{}\" constraints=\"{}\" args=({}) */",
                asm_string,
                constraints,
                arg_strs.join(", ")
            );
            let _ = writeln!(out, "  {} {} = 0; /* asm result */", result_ty.name(), v);
        }
        Op::Syscall { number, args, .. } => {
            let mut call_args = vec![format!("__v{}", number.0)];
            for arg in args {
                call_args.push(format!("__v{}", arg.0));
            }
            let _ = writeln!(
                out,
                "#if defined(__unix__) || defined(__APPLE__)\n  {} {} = (agam_int)syscall({});\n#else\n  {} {} = (agam_int)0; /* Windows direct syscall fallback */\n#endif",
                result_ty.name(),
                v,
                call_args.join(", "),
                result_ty.name(),
                v,
            );
        }
        Op::EnumConstruct { tag, payload } => {
            let _ = writeln!(out, "  {} {} = {{ .tag = {} }};", result_ty.name(), v, tag);
            for (field_index, value) in payload.iter().enumerate() {
                let field = enum_payload_field(value_type(layout, *value));
                let _ = writeln!(
                    out,
                    "  {}.payload[{}].{} = __v{};",
                    v, field_index, field, value.0
                );
            }
        }
        Op::EnumTag(value) => {
            let _ = writeln!(out, "  {} {} = __v{}.tag;", result_ty.name(), v, value.0);
        }
        Op::EnumPayload { value, field_index } => {
            let field = enum_payload_field(result_ty);
            let _ = writeln!(
                out,
                "  {} {} = __v{}.payload[{}].{};",
                result_ty.name(),
                v,
                value.0,
                field_index,
                field
            );
        }
        Op::StructConstruct { fields, .. } => {
            let _ = writeln!(out, "  {} {} = {{0}};", result_ty.name(), v);
            for (field_index, (_name, value)) in fields.iter().enumerate() {
                let field = enum_payload_field(value_type(layout, *value));
                let _ = writeln!(
                    out,
                    "  {}.fields[{}].{} = __v{};",
                    v, field_index, field, value.0
                );
            }
        }
    }
}

fn emit_terminator(out: &mut String, term: &Terminator, _layout: &FunctionLayout, is_main: bool) {
    match term {
        Terminator::Return(val) => {
            if is_main {
                let _ = writeln!(out, "  return (int)__v{};", val.0);
            } else {
                let _ = writeln!(out, "  return __v{};", val.0);
            }
        }
        Terminator::ReturnVoid => {
            let _ = writeln!(out, "  return 0;");
        }
        Terminator::Jump(block) => {
            let _ = writeln!(out, "  goto block_{};", block.0);
        }
        Terminator::Branch {
            condition,
            then_block,
            else_block,
        } => {
            let _ = writeln!(
                out,
                "  if (__v{}) goto block_{}; else goto block_{};",
                condition.0, then_block.0, else_block.0
            );
        }
        Terminator::Switch {
            discriminant,
            cases,
            default,
        } => {
            let _ = writeln!(out, "  switch (__v{}) {{", discriminant.0);
            for (value, target) in cases {
                let _ = writeln!(out, "    case {}: goto block_{};", value, target.0);
            }
            let _ = writeln!(out, "    default: goto block_{};", default.0);
            let _ = writeln!(out, "  }}");
        }
        Terminator::Unreachable => {
            let _ = writeln!(out, "  __builtin_unreachable();");
        }
    }
}

fn emit_print_value(out: &mut String, value: ValueId, ty: CType) {
    match ty {
        CType::Str => {
            let _ = writeln!(out, "  printf(\"%s\", (agam_str)__v{});", value.0);
        }
        CType::OpaquePtr => {
            let _ = writeln!(out, "  printf(\"%p\", (void*)__v{});", value.0);
        }
        CType::Float => {
            let _ = writeln!(out, "  printf(\"%.17g\", (double)__v{});", value.0);
        }
        CType::Bool => {
            let _ = writeln!(
                out,
                "  printf(\"%s\", __v{} ? \"true\" : \"false\");",
                value.0
            );
        }
        CType::Int => {
            let _ = writeln!(out, "  printf(\"%lld\", (long long)__v{});", value.0);
        }
        CType::Tensor => {
            let _ = writeln!(out, "  printf(\"<tensor:%p>\", (void*)__v{});", value.0);
        }
        CType::DataFrame => {
            let _ = writeln!(out, "  printf(\"<dataframe:%p>\", (void*)__v{});", value.0);
        }
        CType::Enum => {
            let _ = writeln!(out, "  printf(\"<enum:%d>\", __v{}.tag);", value.0);
        }
        CType::Struct => {
            let _ = writeln!(out, "  printf(\"<struct>\");");
        }
    }
}

fn binop_to_c(op: MirBinOp) -> &'static str {
    match op {
        MirBinOp::Add => "+",
        MirBinOp::Sub => "-",
        MirBinOp::Mul => "*",
        MirBinOp::Div => "/",
        MirBinOp::Mod => "%",
        MirBinOp::Eq => "==",
        MirBinOp::NotEq => "!=",
        MirBinOp::Lt => "<",
        MirBinOp::LtEq => "<=",
        MirBinOp::Gt => ">",
        MirBinOp::GtEq => ">=",
        MirBinOp::And => "&&",
        MirBinOp::Or => "||",
        MirBinOp::BitAnd => "&",
        MirBinOp::BitOr => "|",
        MirBinOp::BitXor => "^",
        MirBinOp::Shl => "<<",
        MirBinOp::Shr => ">>",
    }
}

fn unop_to_c(op: MirUnOp) -> &'static str {
    match op {
        MirUnOp::Neg => "-",
        MirUnOp::Not => "!",
        MirUnOp::BitNot => "~",
    }
}

fn mangle_name(name: &str) -> String {
    format!("agam_{}", name.replace("::", "_").replace(".", "_"))
}

fn mangle_local(name: &str) -> String {
    format!("_local_{}", name.replace("::", "_").replace(".", "_"))
}

fn escape_c_string(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\t', "\\t")
}

#[cfg(test)]
mod tests {
    use super::*;
    use agam_errors::span::SourceId;
    use agam_hir::lower::HirLowering;
    use agam_lexer::Lexer;
    use agam_mir::lower::MirLowering;

    fn compile_to_c(source: &str) -> String {
        let source_id = SourceId(0);
        let mut lexer = Lexer::new(source, source_id);
        let mut tokens = Vec::new();
        loop {
            let tok = lexer.next_token();
            let is_eof = tok.kind == agam_lexer::TokenKind::Eof;
            tokens.push(tok);
            if is_eof {
                break;
            }
        }
        let mut parser = agam_parser::Parser::new(tokens);
        let module = parser.parse_module(source_id).expect("parse failed");

        let mut hir_lower = HirLowering::new();
        let hir = hir_lower.lower_module(&module);

        let mut mir_lower = MirLowering::new();
        let mut mir = mir_lower.lower_module(&hir);
        agam_mir::opt::optimize_module(&mut mir);

        emit_c(&mir)
    }

    /// Like `compile_to_c` but skips the MIR optimization pass so dead
    /// locals survive for codegen layout verification.
    fn compile_to_c_unoptimized(source: &str) -> String {
        let source_id = SourceId(0);
        let mut lexer = Lexer::new(source, source_id);
        let mut tokens = Vec::new();
        loop {
            let tok = lexer.next_token();
            let is_eof = tok.kind == agam_lexer::TokenKind::Eof;
            tokens.push(tok);
            if is_eof {
                break;
            }
        }
        let mut parser = agam_parser::Parser::new(tokens);
        let module = parser.parse_module(source_id).expect("parse failed");

        let mut hir_lower = HirLowering::new();
        let hir = hir_lower.lower_module(&module);

        let mut mir_lower = MirLowering::new();
        let mir = mir_lower.lower_module(&hir);

        emit_c(&mir)
    }

    #[test]
    fn test_emit_main_function() {
        let c = compile_to_c("fn main(): return 42");
        assert!(
            c.contains("int main("),
            "C output should have main function"
        );
        assert!(c.contains("42"), "C output should have the literal 42");
        assert!(c.contains("return"), "C output should have return");
    }

    #[test]
    fn test_emit_includes() {
        let c = compile_to_c("fn main(): return 0");
        assert!(c.contains("#include <stdio.h>"));
        assert!(c.contains("#include <stdint.h>"));
    }

    #[test]
    fn test_emit_binary_op() {
        let c = compile_to_c("fn main(): let x = 1 + 2");
        assert!(c.contains("+"), "C output should contain addition");
    }

    #[test]
    fn test_emit_print_call() {
        let c = compile_to_c("fn main(): print(42)");
        assert!(
            c.contains("printf"),
            "C output should emit printf for print()"
        );
    }

    #[test]
    fn test_emit_type_aliases() {
        let c = compile_to_c("fn main(): return 0");
        assert!(c.contains("typedef int64_t agam_int;"));
        assert!(c.contains("typedef double agam_float;"));
    }

    #[test]
    fn test_emit_enum_constructor_uses_tagged_union_layout() {
        let c = compile_to_c_unoptimized(
            "enum Option { Some(i32), None }\nfn main(): let value = Some(42)",
        );
        assert!(c.contains("} AgamEnumPayload;"));
        assert!(c.contains("} AgamEnum;"));
        assert!(c.contains("AgamEnum __v"));
        assert!(c.contains(".payload[0].int_value = __v"));
        assert!(c.contains("AgamEnum _local_value = {0};"));
    }

    #[test]
    fn test_emit_struct_constructor_uses_aggregate_layout() {
        let c = compile_to_c_unoptimized(
            "struct Point { x: i32, y: i32 }\nfn main() { let point = Point { x: 3, y: 4 }; }",
        );
        assert!(c.contains("} AgamStruct;"));
        assert!(c.contains("AgamStruct __v"));
        assert!(c.contains(".fields[0].int_value = __v"));
        assert!(c.contains(".fields[1].int_value = __v"));
        assert!(c.contains("AgamStruct _local_point = {0};"));
    }

    #[test]
    fn test_emit_string_local_type() {
        let c = compile_to_c("fn main() { let name = \"World\"; print(name); }");
        assert!(c.contains("agam_str __v"));
        assert!(c.contains("printf(\"%s\""));
    }

    #[test]
    fn test_emit_float_type() {
        let c = compile_to_c("fn main() { let x = 1.5 + 2.5; }");
        assert!(c.contains("agam_float"));
    }

    #[test]
    fn test_non_main_returns_do_not_truncate_to_int() {
        let c =
            compile_to_c("fn add(a: i32) -> i32 { return a + 1; } fn main() { return add(41); }");
        assert!(c.contains("agam_add("));
        assert!(c.contains("return __v"));
    }

    #[test]
    fn test_ml_runtime_handles_emit_without_external_stubs() {
        let c = compile_to_c(
            "fn main() { \
                let df = dataframe_build_sin(32); \
                let filtered = dataframe_filter_gt(df, 0.5); \
                let grouped = dataframe_group_by(filtered, 8); \
                let mean = dataframe_mean(grouped); \
                print(mean); \
                dataframe_free(grouped); \
                dataframe_free(filtered); \
                dataframe_free(df); \
            }",
        );
        assert!(c.contains("typedef struct AgamDataFrame"));
        assert!(c.contains("AgamDataFrame* __v"));
        assert!(!c.contains("/* ── External function stubs ── */"));
    }

    #[test]
    fn test_tensor_runtime_handles_emit() {
        let c = compile_to_c(
            "fn main() { \
                let input = tensor_fill_rand(8, 8, 0.25); \
                let dense = dense_layer(input, 4, 0.5); \
                let conv = conv2d(input, 3, 0.75); \
                let score = tensor_checksum(dense) + tensor_checksum(conv); \
                print(score); \
                tensor_free(conv); \
                tensor_free(dense); \
                tensor_free(input); \
            }",
        );
        assert!(c.contains("typedef struct AgamTensor"));
        assert!(c.contains("AgamTensor* __v"));
        assert!(c.contains("agam_dense_layer"));
        assert!(c.contains("agam_conv2d"));
    }

    #[test]
    fn test_adam_builtin_returns_float() {
        let c = compile_to_c(
            "fn main() { let loss = adam(-1.0, 2.0, 0.001, 64, 0.0001); print(loss); }",
        );
        assert!(c.contains("agam_adam"));
        assert!(c.contains("agam_float __v"));
    }

    #[test]
    fn test_full_pipeline() {
        let c = compile_to_c("fn main(): let x = 10 + 20");
        // Should produce valid-looking C code
        assert!(c.contains("int main("));
        assert!(c.contains("return"));
    }

    #[test]
    fn test_emit_effect_perform_filesystem() {
        let c = compile_to_c("fn main() { perform FileSystem.exists(\".\"); }");
        assert!(
            c.contains("agam_effect_FileSystem_exists"),
            "C output should call agam_effect_FileSystem_exists, not a TODO stub"
        );
        assert!(
            !c.contains("/* TODO: effect"),
            "C output should not contain TODO effect stubs"
        );
    }

    #[test]
    fn test_emit_effect_perform_console() {
        let c = compile_to_c("fn main() { perform Console.println(\"hello\"); }");
        assert!(
            c.contains("agam_effect_Console_println"),
            "C output should call agam_effect_Console_println"
        );
    }

    #[test]
    fn test_effect_prelude_emitted() {
        let c = compile_to_c("fn main(): return 0");
        assert!(
            c.contains("Agam Effect Runtime"),
            "C output should include the effect runtime prelude"
        );
        assert!(
            c.contains("agam_effect_FileSystem_exists"),
            "effect prelude should define FileSystem.exists"
        );
        assert!(
            c.contains("agam_effect_Console_println"),
            "effect prelude should define Console.println"
        );
    }

    #[test]
    fn test_gpu_host_prelude_emitted() {
        let c = compile_to_c(
            "fn main() { let ptr = gpu_malloc(16); gpu_memcpy_to_device(ptr, \"abcd\", 4); gpu_memcpy_to_host(\"wxyz\", ptr, 4); gpu_free(ptr); }",
        );
        assert!(c.contains("void* agam_gpu_malloc"));
        assert!(c.contains("agam_gpu_memcpy_to_device"));
        assert!(c.contains("agam_gpu_memcpy_to_host"));
        assert!(c.contains("agam_gpu_free"));
        assert!(c.contains("void* __v"));
    }

    #[test]
    fn test_emit_struct_field_access_uses_indexed_payload() {
        let c = compile_to_c_unoptimized(
            "struct Point { x: i32, y: i32 }\nfn main() { let p = Point { x: 3, y: 4 }; let v = p.x; }",
        );
        // Field access should use indexed payload extraction
        assert!(
            c.contains(".fields[0].int_value"),
            "expected field access to use .fields[0].int_value, got:\n{c}"
        );
    }

    #[test]
    fn test_codegen_c_syscall_emission() {
        let b0 = BlockId(0);
        let v_num = ValueId(0);
        let v_arg = ValueId(1);
        let v_dst = ValueId(2);

        let module = MirModule {
            functions: vec![MirFunction {
                name: "main".into(),
                generics: vec![],
                params: vec![],
                return_ty: agam_sema::symbol::TypeId(1),
                entry: b0,
                blocks: vec![BasicBlock {
                    id: b0,
                    instructions: vec![
                        Instruction {
                            result: v_num,
                            ty: agam_sema::symbol::TypeId(1),
                            op: Op::ConstInt(39),
                        },
                        Instruction {
                            result: v_arg,
                            ty: agam_sema::symbol::TypeId(1),
                            op: Op::ConstInt(0),
                        },
                        Instruction {
                            result: v_dst,
                            ty: agam_sema::symbol::TypeId(1),
                            op: Op::Syscall {
                                number: v_num,
                                args: vec![v_arg],
                                dst: v_dst,
                            },
                        },
                    ],
                    terminator: Terminator::Return(v_dst),
                }],
                target: Default::default(),
                gpu_config: None,
            }],
            struct_layouts: HashMap::new(),
            enum_layouts: HashMap::new(),
        };

        let c_code = emit_c(&module);
        assert!(
            c_code.contains("syscall(__v0, __v1)"),
            "expected C code to contain syscall(__v0, __v1), got:\n{c_code}"
        );
    }

    #[test]
    fn test_codegen_c_arc_opcodes_emission() {
        let b0 = BlockId(0);
        let v_alloc = ValueId(0);
        let v_const = ValueId(1);
        let v_store = ValueId(2);
        let v_load = ValueId(3);
        let v_retain = ValueId(4);
        let v_release = ValueId(5);
        let v_drop = ValueId(6);

        let module = MirModule {
            functions: vec![MirFunction {
                name: "test_arc_emit".into(),
                generics: vec![],
                params: vec![],
                return_ty: agam_sema::symbol::TypeId(1),
                entry: b0,
                blocks: vec![BasicBlock {
                    id: b0,
                    instructions: vec![
                        Instruction {
                            result: v_alloc,
                            ty: agam_sema::symbol::TypeId(1),
                            op: Op::ArcAlloc {
                                name: "buf".into(),
                                ty: agam_sema::symbol::TypeId(1),
                            },
                        },
                        Instruction {
                            result: v_const,
                            ty: agam_sema::symbol::TypeId(1),
                            op: Op::ConstInt(100),
                        },
                        Instruction {
                            result: v_store,
                            ty: agam_sema::symbol::TypeId(1),
                            op: Op::StoreLocal {
                                name: "buf".into(),
                                value: v_const,
                            },
                        },
                        Instruction {
                            result: v_load,
                            ty: agam_sema::symbol::TypeId(1),
                            op: Op::LoadLocal("buf".into()),
                        },
                        Instruction {
                            result: v_retain,
                            ty: agam_sema::symbol::TypeId(1),
                            op: Op::ArcRetain { value: v_load },
                        },
                        Instruction {
                            result: v_release,
                            ty: agam_sema::symbol::TypeId(0),
                            op: Op::ArcRelease { value: v_retain },
                        },
                        Instruction {
                            result: v_drop,
                            ty: agam_sema::symbol::TypeId(0),
                            op: Op::StackDrop { value: v_alloc },
                        },
                    ],
                    terminator: Terminator::Return(v_retain),
                }],
                target: Default::default(),
                gpu_config: None,
            }],
            struct_layouts: HashMap::new(),
            enum_layouts: HashMap::new(),
        };

        let c_code = emit_c(&module);
        assert!(c_code.contains("_local_buf = 0;"), "C was:\n{c_code}");
        assert!(c_code.contains("_local_buf = __v1;"), "C was:\n{c_code}");
        assert!(c_code.contains("__v4 = __v3;"), "C was:\n{c_code}");
    }

    #[test]
    fn test_stack_drop_destructor_string_emits_free() {
        let b0 = BlockId(0);
        let v_str = ValueId(0);
        let v_drop = ValueId(1);

        let module = MirModule {
            functions: vec![MirFunction {
                name: "test_string_drop".into(),
                generics: vec![],
                params: vec![],
                return_ty: agam_sema::symbol::TypeId(0),
                entry: b0,
                blocks: vec![BasicBlock {
                    id: b0,
                    instructions: vec![
                        Instruction {
                            result: v_str,
                            ty: agam_sema::symbol::TypeId(3), // Str
                            op: Op::ArcAlloc {
                                name: "s".into(),
                                ty: agam_sema::symbol::TypeId(3),
                            },
                        },
                        Instruction {
                            result: v_drop,
                            ty: agam_sema::symbol::TypeId(0),
                            op: Op::StackDrop { value: v_str },
                        },
                    ],
                    terminator: Terminator::ReturnVoid,
                }],
                target: Default::default(),
                gpu_config: None,
            }],
            struct_layouts: HashMap::new(),
            enum_layouts: HashMap::new(),
        };

        let c_code = emit_c(&module);
        assert!(
            c_code.contains("free((void*)__v0);"),
            "Expected free for string buffer drop in C, got:\n{c_code}"
        );
    }

    #[test]
    fn test_stack_drop_destructor_struct_custom_hook_emitted() {
        let b0 = BlockId(0);
        let b_drop = BlockId(0);

        let v_p = ValueId(0);
        let v_x = ValueId(1);
        let v_y = ValueId(2);
        let v_alloc = ValueId(3);
        let v_drop = ValueId(4);

        let point_ty = agam_sema::symbol::TypeId(50);

        let mut struct_layouts = HashMap::new();
        struct_layouts.insert(
            "Point".into(),
            StructLayout {
                name: "Point".into(),
                fields: vec!["x".into(), "y".into()],
            },
        );

        let module = MirModule {
            functions: vec![
                // Destructor hook: fn __agam_drop_Point(p: Point)
                MirFunction {
                    name: "__agam_drop_Point".into(),
                    generics: vec![],
                    params: vec![MirParam {
                        name: "p".into(),
                        value: v_p,
                        ty: point_ty,
                        gpu_abi: Default::default(),
                        memory_type: None,
                    }],
                    return_ty: agam_sema::symbol::TypeId(0),
                    entry: b_drop,
                    blocks: vec![BasicBlock {
                        id: b_drop,
                        instructions: vec![],
                        terminator: Terminator::ReturnVoid,
                    }],
                    target: Default::default(),
                    gpu_config: None,
                },
                // Calling function: constructs Point and drops it
                MirFunction {
                    name: "use_point".into(),
                    generics: vec![],
                    params: vec![],
                    return_ty: agam_sema::symbol::TypeId(0),
                    entry: b0,
                    blocks: vec![BasicBlock {
                        id: b0,
                        instructions: vec![
                            Instruction {
                                result: v_x,
                                ty: agam_sema::symbol::TypeId(1),
                                op: Op::ConstInt(10),
                            },
                            Instruction {
                                result: v_y,
                                ty: agam_sema::symbol::TypeId(1),
                                op: Op::ConstInt(20),
                            },
                            Instruction {
                                result: v_alloc,
                                ty: point_ty,
                                op: Op::StructConstruct {
                                    name: "Point".into(),
                                    fields: vec![("x".into(), v_x), ("y".into(), v_y)],
                                },
                            },
                            Instruction {
                                result: v_drop,
                                ty: agam_sema::symbol::TypeId(0),
                                op: Op::StackDrop { value: v_alloc },
                            },
                        ],
                        terminator: Terminator::ReturnVoid,
                    }],
                    target: Default::default(),
                    gpu_config: None,
                },
            ],
            struct_layouts,
            enum_layouts: HashMap::new(),
        };

        let c_code = emit_c(&module);
        assert!(
            c_code.contains("agam___agam_drop_Point(__v3);"),
            "Expected call to destructor hook agam___agam_drop_Point in C, got:\n{c_code}"
        );
    }
}

//! Scoped Differential Testing Suite (JIT vs. LLVM AOT Parity).
//!
//! Verifies execution and semantics parity between the Cranelift JIT backend and
//! the LLVM AOT emitter across core arithmetic, control flow, functions, recursion,
//! and buffer operations.

use agam_errors::span::SourceId;
use agam_hir::lower::HirLowering;
use agam_lexer::tokenize;
use agam_mir::lower::MirLowering;
use agam_mir::opt::optimize_module;
use agam_parser::parse;

/// Compiles source to optimized MIR module.
pub fn compile_to_mir(src: &str) -> Result<agam_mir::ir::MirModule, String> {
    let source_id = SourceId(0);
    let tokens = tokenize(src, source_id);
    let ast = parse(tokens, source_id).map_err(|e| format!("parse error: {e:?}"))?;

    let mut hir_lowering = HirLowering::new();
    let hir = hir_lowering.lower_module(&ast);
    let mut mir_lowering = MirLowering::new();
    let mut mir = mir_lowering.lower_module(&hir);
    optimize_module(&mut mir);
    Ok(mir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_source;
    use agam_codegen::llvm_emitter::emit_llvm;

    #[test]
    fn test_differential_arithmetic_and_control_flow() -> Result<(), Box<dyn std::error::Error>> {
        let src = r#"
fn compute(a: i32, b: i32) -> i32:
    let mut sum = 0
    let mut i = a
    while i <= b:
        sum = sum + i
        i = i + 1
    return sum

@test
fn test_compute_range() -> bool:
    return compute(1, 10) == 55
"#;
        // 1. Verify JIT execution
        let summary = run_source(src, "memory://diff_compute.agam")?;
        assert_eq!(summary.passed(), 1, "JIT test execution failed");

        // 2. Verify LLVM IR emission parity
        let mir = compile_to_mir(src)?;
        let llvm_ir = emit_llvm(&mir)?;
        assert!(
            llvm_ir.contains("@agam_compute(") || llvm_ir.contains("@compute("),
            "LLVM must emit compute function signature"
        );
        assert!(
            llvm_ir.contains("add ") || llvm_ir.contains("add nsw "),
            "LLVM must emit addition"
        );
        Ok(())
    }

    #[test]
    fn test_differential_recursive_fibonacci() -> Result<(), Box<dyn std::error::Error>> {
        let src = r#"
fn fib(n: i32) -> i32:
    if n <= 1:
        return n
    return fib(n - 1) + fib(n - 2)

@test
fn test_fibonacci() -> bool:
    return fib(10) == 55
"#;
        // 1. Verify JIT execution
        let summary = run_source(src, "memory://diff_fib.agam")?;
        assert_eq!(summary.passed(), 1, "JIT fib(10) failed");

        // 2. Verify LLVM IR emission parity
        let mir = compile_to_mir(src)?;
        let llvm_ir = emit_llvm(&mir)?;
        assert!(
            llvm_ir.contains("@agam_fib(") || llvm_ir.contains("@fib("),
            "LLVM must emit fib function signature"
        );
        assert!(llvm_ir.contains("call "), "LLVM must emit recursive call");
        Ok(())
    }

    #[test]
    fn test_differential_prime_sieve_logic() -> Result<(), Box<dyn std::error::Error>> {
        let src = r#"
fn count_primes_to(limit: i32) -> i32:
    let mut count = 0
    let mut n = 2
    while n <= limit:
        let mut is_prime = 1
        let mut d = 2
        while d * d <= n:
            if n % d == 0:
                is_prime = 0
                break
            d = d + 1
        if is_prime == 1:
            count = count + 1
        n = n + 1
    return count

@test
fn test_primes() -> bool:
    return count_primes_to(20) == 8
"#;
        // 1. Verify JIT execution
        let summary = run_source(src, "memory://diff_primes.agam")?;
        assert_eq!(summary.passed(), 1, "JIT primes failed");

        // 2. Verify LLVM IR emission parity
        let mir = compile_to_mir(src)?;
        let llvm_ir = emit_llvm(&mir)?;
        assert!(
            llvm_ir.contains("@agam_count_primes_to(") || llvm_ir.contains("@count_primes_to("),
            "LLVM must emit count_primes_to function signature"
        );
        Ok(())
    }

    #[test]
    fn test_cross_backend_fstring_float_matrix_and_len_parity()
    -> Result<(), Box<dyn std::error::Error>> {
        let src = r#"@lang.base
fn main() -> i32:
    let b = true
    print(f"x={42} y={1.5} b={b}")
    let neg: i64 = -42
    let min_i64: i64 = -9223372036854775807 - 1
    print(f"neg={neg} min={min_i64}")
    let s = "hello"
    let empty = ""
    let uni = "héllo 🚀"
    print(s.len())
    print(empty.len())
    print(uni.len())
    print(f"{0.1}")
    print(f"{0.3}")
    print(f"{1.5}")
    print(f"{100.0}")
    print(f"{1234567.0}")
    print(f"{123456789.123}")
    print(f"{1e21}")
    print(f"{1e-7}")
    print(f"{5e-324}")
    print(f"{1.7976931348623157e308}")
    print(f"{0.1 + 0.2}")
    print(f"{0.0 / 0.0}")
    print(f"{1.0 / 0.0}")
    print(f"{-0.0}")
    return 0
"#;
        let mir = compile_to_mir(src)?;

        // 1. Cranelift JIT execution
        let (jit_exit, jit_out) =
            agam_jit::run_main_with_options_captured(&mir, &[], agam_jit::JitOptions::default())?;
        assert_eq!(jit_exit, 0, "JIT main exited non-zero");

        // 2. LLVM AOT compilation & execution
        let llvm_ir = emit_llvm(&mir)?;
        let tmp_dir = std::env::temp_dir();
        let ll_path = tmp_dir.join("agam_diff_fstr_parity.ll");
        let llvm_bin = tmp_dir.join("agam_diff_fstr_parity_llvm");
        std::fs::write(&ll_path, &llvm_ir)?;
        let clang_status = std::process::Command::new("clang")
            .args([
                "-Wno-override-module",
                ll_path.to_str().unwrap_or(""),
                "-lm",
                "-o",
                llvm_bin.to_str().unwrap_or(""),
            ])
            .status()?;
        assert!(clang_status.success(), "clang LLVM link failed");
        let llvm_run = std::process::Command::new(&llvm_bin).output()?;
        assert!(llvm_run.status.success(), "LLVM binary exited non-zero");
        let llvm_out = String::from_utf8_lossy(&llvm_run.stdout).to_string();

        // 3. C backend compilation & execution
        let c_code = agam_codegen::c_emitter::emit_c(&mir);
        let c_path = tmp_dir.join("agam_diff_fstr_parity.c");
        let c_bin = tmp_dir.join("agam_diff_fstr_parity_c");
        std::fs::write(&c_path, &c_code)?;
        let cc_status = std::process::Command::new("cc")
            .args([
                c_path.to_str().unwrap_or(""),
                "-lm",
                "-o",
                c_bin.to_str().unwrap_or(""),
            ])
            .status()?;
        assert!(cc_status.success(), "cc C compile failed");
        let c_run = std::process::Command::new(&c_bin).output()?;
        assert!(c_run.status.success(), "C binary exited non-zero");
        let c_out = String::from_utf8_lossy(&c_run.stdout).to_string();

        let _ = std::fs::remove_file(&ll_path);
        let _ = std::fs::remove_file(&llvm_bin);
        let _ = std::fs::remove_file(&c_path);
        let _ = std::fs::remove_file(&c_bin);

        assert_eq!(
            jit_out, llvm_out,
            "JIT vs LLVM output mismatch:\nJIT:\n{jit_out}\nLLVM:\n{llvm_out}"
        );
        assert_eq!(
            jit_out, c_out,
            "JIT vs C output mismatch:\nJIT:\n{jit_out}\nC:\n{c_out}"
        );
        println!("PARITY_MATRIX_OUTPUT:\n{jit_out}");
        Ok(())
    }

    #[test]
    fn test_cross_backend_array_ops_and_cow_parity() -> Result<(), Box<dyn std::error::Error>> {
        let src = r#"@lang.base
fn main() -> i32:
    a = [10, 20, 30]
    print(a[0])
    a[2] = 99
    print(a[2])
    print(a.len())
    b = a
    b[0] = 77
    print(f"{a[0]} {b[0]}")
    return 0
"#;
        let mir = compile_to_mir(src)?;

        let (jit_exit, jit_out) =
            agam_jit::run_main_with_options_captured(&mir, &[], agam_jit::JitOptions::default())?;
        assert_eq!(jit_exit, 0, "JIT array main exited non-zero");

        let tmp_dir = std::env::temp_dir();

        // LLVM
        let llvm_ir = emit_llvm(&mir)?;
        let ll_path = tmp_dir.join("agam_diff_arr_parity.ll");
        let llvm_bin = tmp_dir.join("agam_diff_arr_parity_llvm");
        std::fs::write(&ll_path, &llvm_ir)?;
        let clang_status = std::process::Command::new("clang")
            .args([
                "-Wno-override-module",
                ll_path.to_str().unwrap_or(""),
                "-lm",
                "-o",
                llvm_bin.to_str().unwrap_or(""),
            ])
            .status()?;
        assert!(clang_status.success(), "clang LLVM link failed");
        let llvm_run = std::process::Command::new(&llvm_bin).output()?;
        assert!(
            llvm_run.status.success(),
            "LLVM array binary exited non-zero"
        );
        let llvm_out = String::from_utf8_lossy(&llvm_run.stdout).to_string();

        // C
        let c_code = agam_codegen::c_emitter::emit_c(&mir);
        let c_path = tmp_dir.join("agam_diff_arr_parity.c");
        let c_bin = tmp_dir.join("agam_diff_arr_parity_c");
        std::fs::write(&c_path, &c_code)?;
        let cc_status = std::process::Command::new("cc")
            .args([
                c_path.to_str().unwrap_or(""),
                "-lm",
                "-o",
                c_bin.to_str().unwrap_or(""),
            ])
            .status()?;
        assert!(cc_status.success(), "cc C compile failed");
        let c_run = std::process::Command::new(&c_bin).output()?;
        assert!(c_run.status.success(), "C array binary exited non-zero");
        let c_out = String::from_utf8_lossy(&c_run.stdout).to_string();

        let _ = std::fs::remove_file(&ll_path);
        let _ = std::fs::remove_file(&llvm_bin);
        let _ = std::fs::remove_file(&c_path);
        let _ = std::fs::remove_file(&c_bin);

        assert_eq!(jit_out, "10\n99\n3\n10 77\n");
        assert_eq!(jit_out, llvm_out, "JIT vs LLVM mismatch");
        assert_eq!(jit_out, c_out, "JIT vs C mismatch");
        println!("ARRAY_PARITY_OUTPUT:\n{jit_out}");
        Ok(())
    }

    #[test]
    fn test_cross_backend_array_bounds_panic_parity() -> Result<(), Box<dyn std::error::Error>> {
        let tmp_dir = std::env::temp_dir();
        let agamc_bin = std::env::current_exe()?
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("agamc"))
            .ok_or("cannot locate target/debug")?;

        for (label, idx_expr, expected_err) in [
            (
                "oob_pos",
                "10",
                "panic: index out of bounds: index 10 out of range for length 3",
            ),
            (
                "oob_neg",
                "-1",
                "panic: index out of bounds: index -1 out of range for length 3",
            ),
        ] {
            let src = format!(
                "@lang.base\nfn main() -> i32:\n    a = [10, 20, 30]\n    print(a[{idx_expr}])\n    return 0\n"
            );
            let src_path = tmp_dir.join(format!("agam_oob_{label}.agam"));
            std::fs::write(&src_path, &src)?;

            // 1. JIT via agamc subprocess (abort() kills child cleanly)
            let jit_out = if agamc_bin.exists() {
                let r = std::process::Command::new(&agamc_bin)
                    .args(["run", "--backend", "jit", src_path.to_str().unwrap_or("")])
                    .output()?;
                assert!(!r.status.success(), "JIT {label} must exit non-zero");
                let stderr = String::from_utf8_lossy(&r.stderr).to_string();
                assert!(
                    stderr.contains(expected_err),
                    "JIT {label} stderr missing `{expected_err}`:\n{stderr}"
                );
                Some(stderr)
            } else {
                None
            };

            let mir = compile_to_mir(&src)?;

            // 2. LLVM
            let llvm_ir = emit_llvm(&mir)?;
            let ll_path = tmp_dir.join(format!("agam_oob_{label}.ll"));
            let llvm_bin = tmp_dir.join(format!("agam_oob_{label}_llvm"));
            std::fs::write(&ll_path, &llvm_ir)?;
            let clang_status = std::process::Command::new("clang")
                .args([
                    "-Wno-override-module",
                    ll_path.to_str().unwrap_or(""),
                    "-lm",
                    "-o",
                    llvm_bin.to_str().unwrap_or(""),
                ])
                .status()?;
            assert!(clang_status.success(), "clang failed for {label}");
            let llvm_run = std::process::Command::new(&llvm_bin).output()?;
            assert!(
                !llvm_run.status.success(),
                "LLVM {label} must exit non-zero"
            );
            let llvm_err = String::from_utf8_lossy(&llvm_run.stderr).to_string();
            assert!(
                llvm_err.contains(expected_err),
                "LLVM {label} stderr missing `{expected_err}`:\n{llvm_err}"
            );

            // 3. C
            let c_code = agam_codegen::c_emitter::emit_c(&mir);
            let c_path = tmp_dir.join(format!("agam_oob_{label}.c"));
            let c_bin = tmp_dir.join(format!("agam_oob_{label}_c"));
            std::fs::write(&c_path, &c_code)?;
            let cc_status = std::process::Command::new("cc")
                .args([
                    c_path.to_str().unwrap_or(""),
                    "-lm",
                    "-o",
                    c_bin.to_str().unwrap_or(""),
                ])
                .status()?;
            assert!(cc_status.success(), "cc failed for {label}");
            let c_run = std::process::Command::new(&c_bin).output()?;
            assert!(!c_run.status.success(), "C {label} must exit non-zero");
            let c_err = String::from_utf8_lossy(&c_run.stderr).to_string();
            assert!(
                c_err.contains(expected_err),
                "C {label} stderr missing `{expected_err}`:\n{c_err}"
            );

            assert_eq!(llvm_err.trim(), c_err.trim(), "LLVM vs C stderr mismatch");
            if let Some(je) = jit_out {
                assert!(
                    je.contains(llvm_err.trim()),
                    "JIT vs LLVM stderr mismatch:\nJIT:\n{je}\nLLVM:\n{llvm_err}"
                );
            }

            let _ = std::fs::remove_file(&src_path);
            let _ = std::fs::remove_file(&ll_path);
            let _ = std::fs::remove_file(&llvm_bin);
            let _ = std::fs::remove_file(&c_path);
            let _ = std::fs::remove_file(&c_bin);
        }
        Ok(())
    }
}

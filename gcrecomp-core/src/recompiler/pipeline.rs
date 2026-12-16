//! Complete Recompilation Pipeline
//!
//! This module orchestrates the complete recompilation process from DOL file to Rust code.
//! It coordinates all analysis and code generation stages in the correct order.
//!
//! # Pipeline Stages
//! 1. **Ghidra Analysis**: Extract function metadata, symbols, and type information
//! 2. **Instruction Decoding**: Decode PowerPC instructions from binary
//! 3. **Control Flow Analysis**: Build control flow graph (CFG)
//! 4. **Data Flow Analysis**: Build def-use chains and perform live variable analysis
//! 5. **Type Inference**: Recover type information for registers and variables
//! 6. **Code Generation**: Generate Rust code from analyzed instructions
//! 7. **Validation**: Validate generated Rust code
//! 8. **Output**: Write generated code to file
//!
//! # Memory Optimizations
//! - Pre-allocate vectors with known capacity where possible
//! - Use `SmallVec` for temporary instruction lists
//! - Avoid unnecessary clones (use references where possible)
//! - Reuse buffers for string concatenation

use crate::recompiler::analysis::control_flow::ControlFlowAnalyzer;
use crate::recompiler::analysis::data_flow::DataFlowAnalyzer;
use crate::recompiler::codegen::CodeGenerator;
use crate::recompiler::decoder::DecodedInstruction;
use crate::recompiler::ghidra::GhidraAnalysis;
use crate::recompiler::parser::DolFile;
use crate::recompiler::validator::CodeValidator;
use anyhow::Result;
use std::collections::HashMap;

/// Recompilation pipeline orchestrator.
///
/// Coordinates all stages of the recompilation process from DOL file parsing
/// to Rust code generation.
pub struct RecompilationPipeline;

/// Mutable context that carries state through pipeline stages.
#[derive(Default)]
pub struct PipelineContext {
    pub dol_file: Option<DolFile>,
    pub ghidra_analysis: Option<GhidraAnalysis>,
    pub instructions: Option<Vec<DecodedInstruction>>,
    pub cfg: Option<crate::recompiler::analysis::control_flow::ControlFlowGraph>,
    pub rust_code: Option<String>,
    pub stats: PipelineStats,
}

/// Statistics collected during pipeline execution.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct PipelineStats {
    pub total_functions: usize,
    pub successful_functions: usize,
    pub failed_functions: usize,
    pub total_instructions: usize,
}

impl PipelineContext {
    pub fn new() -> Self {
        Self::default()
    }
}

impl RecompilationPipeline {
    /// Recompile a DOL file to Rust code.
    ///
    /// # Algorithm
    /// Executes the complete recompilation pipeline:
    /// 1. Analyze with Ghidra to extract metadata
    /// 2. Decode all PowerPC instructions
    /// 3. Build control flow graph
    /// 4. Perform data flow analysis
    /// 5. Infer types
    /// 6. Generate Rust code
    /// 7. Validate generated code
    /// 8. Write output to file
    ///
    /// # Arguments
    /// * `dol_file` - Parsed DOL file structure
    /// * `output_path` - Path to output Rust file
    ///
    /// # Returns
    /// `Result<()>` - Success, or error if any stage fails
    ///
    /// # Errors
    /// Returns error if any pipeline stage fails (Ghidra analysis, decoding, codegen, etc.)
    ///
    /// # Examples
    /// ```rust
    /// let dol_file = DolFile::parse("game.dol")?;
    /// RecompilationPipeline::recompile(&dol_file, "output.rs")?;
    /// ```
    #[inline(never)] // Large function - don't inline
    pub fn recompile(dol_file: &DolFile, output_path: &str) -> Result<()> {
        log::info!("Starting recompilation pipeline...");

        // Optional Dolphin-style patches (GameSettings INI), applied to the DOL so
        // code patches are recompiled and data patches land in the memory image.
        let patched;
        let dol_file = match std::env::var("GCRECOMP_PATCH_FILE") {
            Ok(path) => {
                let names = std::env::var("GCRECOMP_PATCH_NAMES").unwrap_or_default();
                let mut d = dol_file.clone();
                let text = std::fs::read_to_string(&path)?;
                let n = Self::apply_ar_patches(&mut d, &text, &names);
                log::info!("Applied {n} patch writes from {path} [{names}]");
                patched = d;
                &patched
            }
            Err(_) => dol_file,
        };

        // Runtime-switchable patches (GCRECOMP_SWITCH_FILE / GCRECOMP_SWITCH_NAMES):
        // compiled in both ways, chosen by the game at startup.
        let switch_patches = match std::env::var("GCRECOMP_SWITCH_FILE") {
            Ok(path) => {
                let names = std::env::var("GCRECOMP_SWITCH_NAMES").unwrap_or_default();
                let p = Self::parse_ar_cheats(&std::fs::read_to_string(&path)?, &names);
                log::info!("{} switchable patch(es) from {path}", p.len());
                p
            }
            Err(_) => Vec::new(),
        };

        // Step 1: Decode instructions
        log::info!("Step 1: Decoding instructions...");
        let instructions: Vec<DecodedInstruction> = Self::decode_all_instructions(dol_file)?;

        // Step 2: Discover functions. Use Ghidra only if GHIDRA_INSTALL_DIR is set;
        // otherwise fall back to a naive scan of the decoded instructions so the
        // pipeline runs end-to-end with no external tool. ponytail: naive linear
        // sweep (split on `blr`), bounded; swap in Ghidra reachability for accuracy.
        let mut ghidra_analysis: GhidraAnalysis = if let Some(a) = std::env::var("GCRECOMP_SYMBOLS")
            .ok()
            .and_then(|p| Self::symbol_function_discovery(&p))
        {
            log::info!(
                "Step 2: Using {} functions from decomp symbols (GCRECOMP_SYMBOLS)",
                a.functions.len()
            );
            a
        } else if std::env::var("GHIDRA_INSTALL_DIR").is_ok() {
            log::info!("Step 2: Running Ghidra analysis (GHIDRA_INSTALL_DIR set)...");
            GhidraAnalysis::analyze(
                &dol_file.path,
                crate::recompiler::ghidra::GhidraBackend::HeadlessCli,
            )
            .unwrap_or_else(|e| {
                log::warn!("Ghidra analysis failed ({e}); falling back to naive discovery");
                Self::naive_function_discovery(dol_file.entry_point, &instructions)
            })
        } else {
            log::info!("Step 2: No GHIDRA_INSTALL_DIR; using naive function discovery...");
            Self::naive_function_discovery(dol_file.entry_point, &instructions)
        };

        let stubs = Self::drop_data_branch_stubs(&mut ghidra_analysis, dol_file);
        if stubs > 0 {
            log::info!("Dropped {stubs} branch stubs that point at data (export table entries, not code)");
        }
        let mid = Self::add_mid_function_entries(&mut ghidra_analysis, &instructions);
        log::info!("Added {mid} mid-function call entries (e.g. _savefpr_NN/_restfpr_NN)");

        // Step 2b: Enrich functions with derived facts and report coverage.
        let facts =
            crate::recompiler::enrich::enrich_functions(&ghidra_analysis.functions, &instructions);
        let report = crate::recompiler::enrich::CoverageReport::from_facts(&facts);
        log::info!(
            "Enrichment: {} functions ({} leaf, {} with loops); instruction coverage {:.1}% ({}/{} translated)",
            report.functions,
            report.leaf_functions,
            report.functions_with_loops,
            report.instruction_coverage() * 100.0,
            report.translated_instructions,
            report.total_instructions,
        );

        // Step 3: Control flow analysis
        log::info!("Step 3: Building control flow graph...");
        let cfg = ControlFlowAnalyzer::build_cfg(&instructions, 0u32)?;

        // Step 4: Data flow analysis
        log::info!("Step 4: Performing data flow analysis...");
        let _def_use_chains = DataFlowAnalyzer::build_def_use_chains(&instructions);
        let _live_analysis = DataFlowAnalyzer::live_variable_analysis(&cfg);

        // Step 5: Type inference
        log::info!("Step 5: Inferring types...");
        // Would use function metadata from Ghidra

        // Step 6: Code generation
        log::info!("Step 6: Generating Rust code...");
        let mut codegen: CodeGenerator =
            CodeGenerator::new()
                .with_jump_targets(Self::data_code_pointers(dol_file))
                .with_switches(Self::text_switches(dol_file, &switch_patches));

        // Pre-allocate string buffer with estimated capacity
        // Estimate: ~1000 bytes per function on average
        let estimated_capacity: usize = ghidra_analysis.functions.len() * 1000usize;
        let mut rust_code: String = String::with_capacity(estimated_capacity);

        // Add module header
        rust_code.push_str("//! Recompiled GameCube game functions\n");
        rust_code.push_str("//! Generated by GCRecomp\n");
        rust_code
            .push_str("#![allow(warnings, clippy::all, clippy::pedantic, clippy::nursery)]\n\n");
        rust_code.push_str("use gcrecomp_core::runtime::context::CpuContext;\n");
        rust_code.push_str("use gcrecomp_core::runtime::memory::MemoryManager;\n");
        rust_code.push_str("use gcrecomp_core::runtime::ppc::*;\n");
        rust_code.push_str("use anyhow::Result;\n\n");
        rust_code.push_str(&format!(
            "/// Original DOL entry-point address (call via `call_function_by_address`).\npub const ENTRY_POINT: u32 = 0x{:08X};\n\n",
            dol_file.entry_point
        ));

        let total_functions: usize = ghidra_analysis.functions.len();
        let mut successful_functions: usize = 0usize;
        let mut failed_functions: usize = 0usize;

        for (idx, func) in ghidra_analysis.functions.iter().enumerate() {
            // Progress reporting
            if idx % 10 == 0 || idx == total_functions - 1 {
                log::info!(
                    "Generating code for function {}/{} ({}%) - {}",
                    idx + 1,
                    total_functions,
                    ((idx + 1) * 100) / total_functions.max(1),
                    func.name
                );
            }

            // Get instructions for this function using address-based mapping
            let func_instructions: Vec<DecodedInstruction> =
                Self::map_instructions_to_function(func, &instructions);

            if func_instructions.is_empty() {
                log::warn!(
                    "Function {} at 0x{:08X} has no instructions, skipping",
                    func.name,
                    func.address
                );
                failed_functions += 1;
                continue;
            }

            // Generate function code
            let func_metadata = crate::recompiler::analysis::FunctionMetadata {
                address: func.address,
                name: func.name.clone(),
                size: func.size,
                calling_convention: func.calling_convention.clone(),
                parameters: func
                    .parameters
                    .iter()
                    .map(|p| crate::recompiler::analysis::ParameterInfo {
                        name: p.name.clone(),
                        type_info: crate::recompiler::analysis::TypeInfo::Unknown,
                        register: None,
                        stack_offset: p.offset.unwrap_or(0),
                    })
                    .collect(),
                return_type: None,
                local_variables: func
                    .local_variables
                    .iter()
                    .map(|v| crate::recompiler::analysis::VariableInfo {
                        name: v.name.clone(),
                        type_info: crate::recompiler::analysis::TypeInfo::Unknown,
                        stack_offset: v.offset,
                        scope_start: 0u32,
                        scope_end: 0u32,
                    })
                    .collect(),
                basic_blocks: vec![],
            };

            match codegen.generate_function(&func_metadata, &func_instructions) {
                Ok(func_code) => {
                    rust_code.push_str(&func_code);
                    rust_code.push('\n');
                    successful_functions += 1;
                }
                Err(e) => {
                    log::warn!(
                        "Failed to generate code for function {} at 0x{:08X}: {}",
                        func.name,
                        func.address,
                        e
                    );
                    failed_functions += 1;
                    // Generate a stub function instead
                    rust_code.push_str(&format!(
                        "// Stub for function {} at 0x{:08X} (generation failed: {})\n",
                        func.name, func.address, e
                    ));
                    rust_code.push_str(&format!(
                        "pub fn {}_0x{:08X}(_ctx: &mut CpuContext, _memory: &mut MemoryManager) -> Result<Option<u32>> {{\n",
                        codegen.sanitize_identifier(&func.name),
                        func.address
                    ));
                    rust_code
                        .push_str("    log::warn!(\"Function stub called - not implemented\");\n");
                    rust_code.push_str("    Ok(None)\n");
                    rust_code.push_str("}\n\n");
                }
            }
        }

        log::info!(
            "Code generation complete: {} successful, {} failed out of {} total functions",
            successful_functions,
            failed_functions,
            total_functions
        );

        rust_code = Self::link_direct_calls(&rust_code, &Self::function_names(&ghidra_analysis, &codegen));
        rust_code = Self::add_longjmp_unwinding(
            &rust_code,
            &Self::setjmp_names(&ghidra_analysis, &codegen, dol_file),
        );

        // Add function dispatcher at the end
        rust_code.push_str("\n/// Function dispatcher - calls recompiled functions by address\n");
        rust_code
            .push_str("/// This is generated automatically to handle indirect function calls\n");
        rust_code.push_str("pub fn call_function_by_address(\n");
        rust_code.push_str("    address: u32,\n");
        rust_code.push_str("    ctx: &mut CpuContext,\n");
        rust_code.push_str("    memory: &mut MemoryManager,\n");
        rust_code.push_str(") -> Result<Option<u32>> {\n");
        rust_code.push_str("    // Static function address mapping\n");
        rust_code.push_str("    match address {\n");

        // Add function address mappings
        for func in ghidra_analysis.functions.iter() {
            let func_name = if func.name.is_empty() || func.name.starts_with("sub_") {
                format!("func_0x{:08X}", func.address)
            } else {
                format!(
                    "{}_{:08X}",
                    codegen.sanitize_identifier(&func.name),
                    func.address
                )
            };
            rust_code.push_str(&format!(
                "        0x{:08X}u32 => {}(ctx, memory),\n",
                func.address, func_name
            ));
        }

        // Unknown address (e.g. an indirect branch to an address we didn't
        // recompile): report it once per address (missing_call dedupes, so a
        // bctr-to-CTR loop can't flood the log) and return.
        // A REL module's function (static address, or where the game loaded
        // the module): see runtime::rel.
        rust_code.push_str(
            "        _ => {\n            if let Some(r) = gcrecomp_core::runtime::rel::dispatch(address, ctx, memory) {\n                return r;\n            }\n            gcrecomp_core::runtime::missing_call(address);\n            Ok(None)\n        }\n",
        );
        rust_code.push_str("    }\n");
        rust_code.push_str("}\n\n");

        // Switchable patches: (name, [(address, value)]). Code writes are compiled
        // in behind `runtime::patch_on(index)`; the game applies the rest (data
        // writes) to RAM itself while a patch is on.
        rust_code.push_str("/// Runtime-switchable patches: (name, [(address, 32-bit value)]).\n");
        rust_code.push_str("pub static PATCHES: &[(&str, &[(u32, u32)])] = &[\n");
        for (name, writes) in &switch_patches {
            let w: Vec<String> = writes.iter().map(|(a, v)| format!("(0x{a:08X}, 0x{v:08X})")).collect();
            rust_code.push_str(&format!("    ({name:?}, &[{}]),\n", w.join(", ")));
        }
        rust_code.push_str("];\n\n");

        // Symbol table for host-side HLE hooks (resolved by name at startup).
        rust_code.push_str("/// (address, symbol name) of every recompiled function.\n");
        rust_code.push_str("pub static SYMBOLS: &[(u32, &str)] = &[\n");
        for func in ghidra_analysis.functions.iter() {
            rust_code.push_str(&format!("    (0x{:08X}, {:?}),\n", func.address, func.name));
        }
        rust_code.push_str("];\n\n");

        // Memory image loader: the DOL's text+data sections are serialized to a
        // sidecar `game_image.bin` and embedded, so the game can load real data
        // into RAM before running recompiled code (otherwise every read is 0).
        rust_code.push_str("/// Embedded initial memory image (DOL sections).\n");
        rust_code
            .push_str("pub static GAME_IMAGE: &[u8] = include_bytes!(\"game_image.bin\");\n\n");
        rust_code.push_str("/// Load the DOL's sections into RAM at their virtual addresses.\n");
        rust_code.push_str("pub fn load_image(memory: &mut MemoryManager) {\n");
        rust_code.push_str("    let img = GAME_IMAGE;\n");
        rust_code.push_str("    let mut p = 0usize;\n");
        rust_code.push_str("    while p + 8 <= img.len() {\n");
        rust_code.push_str(
            "        let addr = u32::from_le_bytes([img[p], img[p + 1], img[p + 2], img[p + 3]]);\n",
        );
        rust_code.push_str("        let len = u32::from_le_bytes([img[p + 4], img[p + 5], img[p + 6], img[p + 7]]) as usize;\n");
        rust_code.push_str("        p += 8;\n");
        rust_code.push_str("        if p + len > img.len() { break; }\n");
        rust_code.push_str("        let _ = memory.load_section(addr, &img[p..p + len]);\n");
        rust_code.push_str("        p += len;\n");
        rust_code.push_str("    }\n");
        rust_code.push_str("}\n");

        // Step 7: Validation
        log::info!("Step 7: Validating generated code...");
        if let Err(e) = CodeValidator::validate_rust_code(&rust_code) {
            // Keep the rejected code so the problem can be found.
            let bad = format!("{output_path}.invalid.rs");
            let _ = std::fs::write(&bad, &rust_code);
            return Err(anyhow::anyhow!("{e}\nThe generated code was saved to {bad}"));
        }

        // Step 8: Write output + the embedded memory image next to it.
        log::info!("Step 8: Writing output to {}...", output_path);
        std::fs::write(output_path, rust_code)?;

        let mut image: Vec<u8> = Vec::new();
        for sec in dol_file
            .text_sections
            .iter()
            .chain(dol_file.data_sections.iter())
        {
            if sec.data.is_empty() {
                continue;
            }
            image.extend_from_slice(&sec.address.to_le_bytes());
            image.extend_from_slice(&(sec.data.len() as u32).to_le_bytes());
            image.extend_from_slice(&sec.data);
        }
        let img_path = std::path::Path::new(output_path).with_file_name("game_image.bin");
        std::fs::write(&img_path, &image)?;
        log::info!(
            "Wrote memory image: {} ({} bytes)",
            img_path.display(),
            image.len()
        );

        // REL modules (GCRECOMP_RELS = .rel files separated by ';'): one Rust
        // module each, in GCRECOMP_REL_OUT (default: rels/ next to the output).
        if let Ok(list) = std::env::var("GCRECOMP_RELS") {
            let rels: Vec<std::path::PathBuf> = list
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(std::path::PathBuf::from)
                .collect();
            let out = std::env::var("GCRECOMP_REL_OUT").map(std::path::PathBuf::from).unwrap_or_else(|_| {
                std::path::Path::new(output_path).with_file_name("rels")
            });
            log::info!("Recompiling {} REL modules into {}", rels.len(), out.display());
            let done = crate::recompiler::rel::recompile_all(dol_file, &rels, &out)?;
            let funcs: usize = done.iter().map(|g| g.functions).sum();
            log::info!("REL modules: {} recompiled, {funcs} functions", done.len());
        }

        log::info!("Recompilation complete!");
        Ok(())
    }

    /// Analyze a DOL without generating code or needing any external tool:
    /// decode, discover functions (naive sweep), and enrich them. Returns the
    /// per-function facts and a whole-program coverage rollup. Used by the
    /// `analyze` CLI command.
    pub fn analyze(
        dol_file: &DolFile,
    ) -> Result<(
        Vec<crate::recompiler::enrich::FunctionFacts>,
        crate::recompiler::enrich::CoverageReport,
    )> {
        let instructions = Self::decode_all_instructions(dol_file)?;
        let analysis = Self::naive_function_discovery(dol_file.entry_point, &instructions);
        let facts = crate::recompiler::enrich::enrich_functions(&analysis.functions, &instructions);
        let report = crate::recompiler::enrich::CoverageReport::from_facts(&facts);
        Ok((facts, report))
    }

    // --- Discrete stage methods for Lua orchestration ---

    /// Stage: Load a DOL file into the pipeline context.
    pub fn stage_load_dol(ctx: &mut PipelineContext, path: &str) -> Result<()> {
        log::info!("Stage: Loading DOL file: {}", path);
        let data = std::fs::read(path)?;
        let dol = crate::recompiler::parser::DolFile::parse(&data, path)?;
        ctx.dol_file = Some(dol);
        Ok(())
    }

    /// Stage: Run Ghidra analysis on the loaded DOL.
    pub fn stage_analyze(ctx: &mut PipelineContext) -> Result<()> {
        log::info!("Stage: Running Ghidra analysis...");
        let dol = ctx
            .dol_file
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No DOL file loaded"))?;
        let analysis =
            GhidraAnalysis::analyze(&dol.path, crate::recompiler::ghidra::GhidraBackend::ReOxide)?;
        ctx.ghidra_analysis = Some(analysis);
        Ok(())
    }

    /// Stage: Decode PowerPC instructions from the DOL.
    pub fn stage_decode(ctx: &mut PipelineContext) -> Result<()> {
        log::info!("Stage: Decoding instructions...");
        let dol = ctx
            .dol_file
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No DOL file loaded"))?;
        let instructions = Self::decode_all_instructions(dol)?;
        ctx.stats.total_instructions = instructions.len();
        ctx.instructions = Some(instructions);
        Ok(())
    }

    /// Stage: Build control flow graph.
    pub fn stage_build_cfg(ctx: &mut PipelineContext) -> Result<()> {
        log::info!("Stage: Building control flow graph...");
        let instructions = ctx
            .instructions
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No instructions decoded"))?;
        let cfg = ControlFlowAnalyzer::build_cfg(instructions, 0u32)?;
        ctx.cfg = Some(cfg);
        Ok(())
    }

    /// Stage: Perform data flow analysis.
    pub fn stage_analyze_data_flow(ctx: &mut PipelineContext) -> Result<()> {
        log::info!("Stage: Performing data flow analysis...");
        let instructions = ctx
            .instructions
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No instructions decoded"))?;
        let cfg = ctx
            .cfg
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No CFG built"))?;
        let _def_use_chains = DataFlowAnalyzer::build_def_use_chains(instructions);
        let _live_analysis = DataFlowAnalyzer::live_variable_analysis(cfg);
        Ok(())
    }

    /// Stage: Infer types (placeholder).
    pub fn stage_infer_types(_ctx: &mut PipelineContext) -> Result<()> {
        log::info!("Stage: Inferring types...");
        Ok(())
    }

    /// Stage: Generate Rust code from analyzed instructions.
    pub fn stage_generate_code(ctx: &mut PipelineContext) -> Result<()> {
        log::info!("Stage: Generating code...");
        let ghidra_analysis = ctx
            .ghidra_analysis
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No Ghidra analysis"))?;
        let instructions = ctx
            .instructions
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No instructions decoded"))?;
        let mut codegen = CodeGenerator::new();

        let estimated_capacity = ghidra_analysis.functions.len() * 1000;
        let mut rust_code = String::with_capacity(estimated_capacity);

        rust_code.push_str("//! Recompiled GameCube game functions\n");
        rust_code.push_str("//! Generated by GCRecomp\n\n");
        rust_code.push_str("use gcrecomp_core::runtime::context::CpuContext;\n");
        rust_code.push_str("use gcrecomp_core::runtime::memory::MemoryManager;\n");
        rust_code.push_str("use anyhow::Result;\n\n");

        let total_functions = ghidra_analysis.functions.len();
        let mut successful = 0usize;
        let mut failed = 0usize;

        for func in ghidra_analysis.functions.iter() {
            let func_instructions = Self::map_instructions_to_function(func, instructions);

            if func_instructions.is_empty() {
                failed += 1;
                continue;
            }

            let func_metadata = crate::recompiler::analysis::FunctionMetadata {
                address: func.address,
                name: func.name.clone(),
                size: func.size,
                calling_convention: func.calling_convention.clone(),
                parameters: func
                    .parameters
                    .iter()
                    .map(|p| crate::recompiler::analysis::ParameterInfo {
                        name: p.name.clone(),
                        type_info: crate::recompiler::analysis::TypeInfo::Unknown,
                        register: None,
                        stack_offset: p.offset.unwrap_or(0),
                    })
                    .collect(),
                return_type: None,
                local_variables: func
                    .local_variables
                    .iter()
                    .map(|v| crate::recompiler::analysis::VariableInfo {
                        name: v.name.clone(),
                        type_info: crate::recompiler::analysis::TypeInfo::Unknown,
                        stack_offset: v.offset,
                        scope_start: 0,
                        scope_end: 0,
                    })
                    .collect(),
                basic_blocks: vec![],
            };

            match codegen.generate_function(&func_metadata, &func_instructions) {
                Ok(func_code) => {
                    rust_code.push_str(&func_code);
                    rust_code.push('\n');
                    successful += 1;
                }
                Err(e) => {
                    failed += 1;
                    rust_code.push_str(&format!(
                        "// Stub for {} at 0x{:08X} (generation failed: {})\n",
                        func.name, func.address, e
                    ));
                    rust_code.push_str(&format!(
                        "pub fn {}_0x{:08X}(_ctx: &mut CpuContext, _memory: &mut MemoryManager) -> Result<Option<u32>> {{\n",
                        codegen.sanitize_identifier(&func.name), func.address
                    ));
                    rust_code.push_str("    Ok(None)\n}\n\n");
                }
            }
        }

        rust_code = Self::link_direct_calls(&rust_code, &Self::function_names(&ghidra_analysis, &codegen));
        if let Some(dol) = ctx.dol_file.as_ref() {
            rust_code = Self::add_longjmp_unwinding(
                &rust_code,
                &Self::setjmp_names(&ghidra_analysis, &codegen, dol),
            );
        }

        // Function dispatcher
        rust_code.push_str("\npub fn call_function_by_address(\n    address: u32,\n    ctx: &mut CpuContext,\n    memory: &mut MemoryManager,\n) -> Result<Option<u32>> {\n    match address {\n");
        for func in ghidra_analysis.functions.iter() {
            let func_name = if func.name.is_empty() || func.name.starts_with("sub_") {
                format!("func_0x{:08X}", func.address)
            } else {
                format!(
                    "{}_{:08X}",
                    codegen.sanitize_identifier(&func.name),
                    func.address
                )
            };
            rust_code.push_str(&format!(
                "        0x{:08X}u32 => {}(ctx, memory),\n",
                func.address, func_name
            ));
        }
        rust_code.push_str(
            "        _ => {\n            gcrecomp_core::runtime::missing_call(address);\n            Ok(None)\n        }\n    }\n}\n",
        );

        ctx.stats.total_functions = total_functions;
        ctx.stats.successful_functions = successful;
        ctx.stats.failed_functions = failed;
        ctx.rust_code = Some(rust_code);
        Ok(())
    }

    /// Stage: Validate generated code.
    pub fn stage_validate(ctx: &mut PipelineContext) -> Result<()> {
        log::info!("Stage: Validating generated code...");
        let code = ctx
            .rust_code
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No code generated"))?;
        CodeValidator::validate_rust_code(code)?;
        Ok(())
    }

    /// Stage: Write output to file.
    pub fn stage_write_output(ctx: &mut PipelineContext, output_path: &str) -> Result<()> {
        log::info!("Stage: Writing output to {}...", output_path);
        let code = ctx
            .rust_code
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No code generated"))?;
        std::fs::write(output_path, code)?;
        Ok(())
    }

    /// Stage: Generate `game/src/assets.rs` to embed the GCFS archive.
    ///
    /// If `game/assets.bin` exists, generates an `include_bytes!` reference.
    /// Otherwise, generates an empty stub so the game crate always compiles.
    pub fn stage_embed_assets() -> Result<()> {
        let assets_bin = std::path::Path::new("game/assets.bin");
        let assets_rs = std::path::Path::new("game/src/assets.rs");

        let content = if assets_bin.exists() {
            let meta = std::fs::metadata(assets_bin)?;
            log::info!(
                "Embedding assets archive ({} bytes) via include_bytes!",
                meta.len()
            );
            "/// Compressed GCFS archive of disc filesystem assets.\n\
             pub static ARCHIVE: &[u8] = include_bytes!(\"../assets.bin\");\n"
                .to_string()
        } else {
            log::info!("No assets.bin found; generating empty asset stub.");
            "/// No disc assets available (DOL-only upload).\n\
             pub static ARCHIVE: &[u8] = &[];\n"
                .to_string()
        };

        std::fs::write(assets_rs, content)?;
        log::info!("Generated {}", assets_rs.display());
        Ok(())
    }

    /// Decode all instructions from a DOL file.
    ///
    /// # Algorithm
    /// Iterates through all executable sections in the DOL file and decodes
    /// PowerPC instructions (4 bytes each, big-endian).
    ///
    /// # Arguments
    /// * `dol_file` - Parsed DOL file structure
    ///
    /// # Returns
    /// `Result<Vec<DecodedInstruction>>` - Vector of decoded instructions
    ///
    /// # Errors
    /// Returns error if DOL file is malformed or decoding fails
    ///
    /// # Memory Optimization
    /// Pre-allocates vector with estimated capacity based on section sizes.
    #[inline] // May be called frequently
    fn decode_all_instructions(dol_file: &DolFile) -> Result<Vec<DecodedInstruction>> {
        // Estimate total instruction count for pre-allocation
        // Only text sections are executable
        let mut estimated_count: usize = 0usize;
        for section in dol_file.text_sections.iter() {
            estimated_count = estimated_count.wrapping_add(section.data.len() / 4usize);
        }

        // Pre-allocate vector with estimated capacity
        let mut instructions: Vec<DecodedInstruction> = Vec::with_capacity(estimated_count);

        // Decode instructions from text sections (executable sections)
        for section in dol_file.text_sections.iter() {
            let data: &[u8] = &section.data;
            let section_address: u32 = section.address;

            // Decode each 4-byte instruction chunk
            for (chunk_index, chunk) in data.chunks_exact(4usize).enumerate() {
                let word: u32 = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                // Calculate instruction address: section base + offset
                let instruction_address: u32 =
                    section_address.wrapping_add((chunk_index * 4usize) as u32);

                if let Ok(decoded) =
                    crate::recompiler::decoder::Instruction::decode(word, instruction_address)
                {
                    instructions.push(decoded);
                }
            }
        }

        Ok(instructions)
    }

    /// Map instructions to a function based on address ranges.
    ///
    /// # Algorithm
    /// Filters instructions that fall within the function's address range:
    /// `func.address <= inst.address < func.address + func.size`
    ///
    /// # Edge Cases
    /// - Functions with overlapping addresses: uses first match (functions sorted by address)
    /// - Instructions outside any function: will be skipped (not included in any function)
    /// - Functions with zero size: minimum size of 4 bytes (one instruction)
    ///
    /// # Arguments
    /// * `func` - Function information from Ghidra analysis
    /// * `instructions` - All decoded instructions from the DOL file
    ///
    /// # Returns
    /// `Vec<DecodedInstruction>` - Instructions belonging to this function
    #[inline] // May be called frequently
    fn map_instructions_to_function(
        func: &crate::recompiler::ghidra::FunctionInfo,
        instructions: &[DecodedInstruction],
    ) -> Vec<DecodedInstruction> {
        // Ensure minimum function size (at least one instruction = 4 bytes)
        let func_size: u32 = if func.size == 0u32 { 4u32 } else { func.size };
        let func_end: u32 = func.address.wrapping_add(func_size);

        instructions
            .iter()
            .filter(|inst| {
                // Check if instruction address falls within function range
                func.address <= inst.address && inst.address < func_end
            })
            .cloned()
            .collect()
    }

    /// Discover functions without Ghidra: a linear sweep over decoded instructions
    /// starting at the DOL entry point, splitting a new function after every `blr`
    /// (return) instruction. Bounded by `GCRECOMP_MAX_FUNCS` (default 64) and
    /// `GCRECOMP_MAX_INSTRS` (default 8192) so a full game (~800k instrs) doesn't
    /// generate Rust that never finishes compiling.
    ///
    /// ponytail: naive heuristic; a real recompiler would use Ghidra/CFG reachability
    /// to find true function boundaries. Raise the env caps for a fuller recompile.
    /// Apply the named cheats from a Dolphin GameSettings INI `[ActionReplay]`
    /// section to the DOL image. Only 32-bit writes (`04aaaaaa vvvvvvvv`) are
    /// supported. `names` is a comma-separated list of `$Name` entries.
    /// Returns the number of writes applied.
    /// Named Action Replay cheats from a Dolphin GameSettings INI, keeping only
    /// 32-bit writes (type 04): (name, [(address, value)]), in `names` order.
    pub fn parse_ar_cheats(ini: &str, names: &str) -> Vec<(String, Vec<(u32, u32)>)> {
        let wanted: Vec<&str> = names.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
        let mut out: Vec<(String, Vec<(u32, u32)>)> = Vec::new();
        let mut cur: Option<usize> = None;
        let mut section_ar = false;
        for line in ini.lines().map(str::trim) {
            if line.starts_with('[') {
                section_ar = line.eq_ignore_ascii_case("[ActionReplay]");
                cur = None;
                continue;
            }
            if !section_ar {
                continue;
            }
            if let Some(name) = line.strip_prefix('$') {
                let name = name.trim();
                cur = wanted.iter().any(|w| w.eq_ignore_ascii_case(name)).then(|| {
                    out.push((name.to_string(), Vec::new()));
                    out.len() - 1
                });
                continue;
            }
            let Some(c) = cur else { continue };
            let mut parts = line.split_whitespace();
            let (Some(a), Some(v)) = (parts.next(), parts.next()) else {
                continue;
            };
            if let (Ok(a), Ok(v)) = (u32::from_str_radix(a, 16), u32::from_str_radix(v, 16)) {
                if a >> 24 == 0x04 {
                    out[c].1.push((0x8000_0000 | (a & 0x01FF_FFFF), v));
                }
            }
        }
        out
    }

    /// Patch writes that land in text sections, for the code generator.
    fn text_switches(
        dol: &DolFile,
        patches: &[(String, Vec<(u32, u32)>)],
    ) -> HashMap<u32, (usize, u32)> {
        let mut m = HashMap::new();
        for (i, (_, writes)) in patches.iter().enumerate() {
            for &(a, v) in writes {
                if dol.text_sections.iter().any(|s| a >= s.address && a + 4 <= s.address + s.data.len() as u32) {
                    m.insert(a, (i, v));
                }
            }
        }
        m
    }

    pub fn apply_ar_patches(dol: &mut DolFile, ini: &str, names: &str) -> usize {
        let wanted: Vec<&str> = names.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
        let mut active = false;
        let mut applied = 0;
        for line in ini.lines().map(str::trim) {
            if line.starts_with('[') {
                active = false;
                continue;
            }
            if let Some(name) = line.strip_prefix('$') {
                active = wanted.iter().any(|w| w.eq_ignore_ascii_case(name.trim()));
                continue;
            }
            if !active {
                continue;
            }
            let mut parts = line.split_whitespace();
            let (Some(a), Some(v)) = (parts.next(), parts.next()) else {
                continue;
            };
            let (Ok(a), Ok(v)) = (u32::from_str_radix(a, 16), u32::from_str_radix(v, 16)) else {
                continue;
            };
            if a >> 24 != 0x04 {
                log::warn!("Unsupported AR code type {:08X} (only 04 = 32-bit write)", a);
                continue;
            }
            let addr = 0x8000_0000 | (a & 0x01FF_FFFF);
            let sec = dol
                .text_sections
                .iter_mut()
                .chain(dol.data_sections.iter_mut())
                .find(|s| addr >= s.address && addr + 4 <= s.address + s.data.len() as u32);
            match sec {
                Some(s) => {
                    let off = (addr - s.address) as usize;
                    s.data[off..off + 4].copy_from_slice(&v.to_be_bytes());
                    applied += 1;
                }
                None => log::warn!("Patch 0x{addr:08X} is outside the DOL (BSS/heap); skipped"),
            }
        }
        applied
    }

    /// Function boundaries from a decomp-toolkit `symbols.txt`
    /// (`name = .text:0x80003100; // type:function size:0x24 ...`).
    /// Returns `None` if the file can't be read or lists no functions.
    /// Several files can be given, separated by `;` (symbols.txt plus the
    /// extra functions a decompile found, `c\new_functions.txt`).
    pub fn symbol_function_discovery(path: &str) -> Option<GhidraAnalysis> {
        use crate::recompiler::ghidra::FunctionInfo;
        let mut functions: Vec<FunctionInfo> = Vec::new();
        let mut any = false;
        for (i, file) in path.split(';').filter(|p| !p.trim().is_empty()).enumerate() {
            let Ok(text) = std::fs::read_to_string(file.trim()) else {
                continue;
            };
            any = true;
            // The extra files only add functions where the first has none: an
            // entry inside a function it already lists is part of that function.
            let mut ranges: Vec<(u32, u32)> = if i > 0 {
                functions.iter().map(|f| (f.address, f.address.wrapping_add(f.size))).collect()
            } else {
                Vec::new()
            };
            ranges.sort_unstable();
            for line in text.lines() {
                if !line.contains("type:function") {
                    continue;
                }
                let Some((name, rest)) = line.split_once(" = ") else {
                    continue;
                };
                let addr = rest
                    .split_once(":0x")
                    .and_then(|(_, a)| u32::from_str_radix(a.split(';').next()?.trim(), 16).ok());
                let size = rest
                    .split_once("size:0x")
                    .and_then(|(_, sz)| u32::from_str_radix(sz.split_whitespace().next()?, 16).ok());
                if let (Some(address), Some(size)) = (addr, size) {
                    let k = ranges.partition_point(|r| r.0 <= address);
                    if k > 0 && address < ranges[k - 1].1 {
                        continue;
                    }
                    functions.push(FunctionInfo {
                        address,
                        name: name.trim().to_string(),
                        size,
                        calling_convention: "default".to_string(),
                        parameters: vec![],
                        return_type: None,
                        local_variables: vec![],
                        basic_blocks: vec![],
                    });
                }
            }
        }
        if !any {
            return None;
        }
        if functions.is_empty() {
            return None;
        }
        functions.sort_by_key(|f| f.address);
        functions.dedup_by_key(|f| f.address);
        Some(GhidraAnalysis {
            functions,
            symbols: vec![],
            decompiled_code: std::collections::HashMap::new(),
            instructions: std::collections::HashMap::new(),
        })
    }

    /// One-instruction "functions" that are only `b X` with X outside every
    /// code section are not code: linkers put tables of them at the end of
    /// .text (an export table; each entry encodes the address of an exported
    /// variable). Recompiled, they would "call" a data address. Returns how
    /// many were dropped.
    fn drop_data_branch_stubs(analysis: &mut GhidraAnalysis, dol: &DolFile) -> usize {
        let word = |a: u32| {
            dol.text_sections.iter().find_map(|s| {
                let off = a.checked_sub(s.address)? as usize;
                let b = s.data.get(off..off + 4)?;
                Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
            })
        };
        let in_code = |a: u32| {
            dol.text_sections
                .iter()
                .any(|s| a >= s.address && a < s.address + s.data.len() as u32)
        };
        let before = analysis.functions.len();
        analysis.functions.retain(|f| {
            if f.size != 4 {
                return true;
            }
            match word(f.address) {
                Some(w) if w >> 26 == 18 && w & 3 == 0 => {
                    let disp = ((w & 0x03FF_FFFC) as i32) << 6 >> 6;
                    in_code(f.address.wrapping_add(disp as u32))
                }
                _ => true,
            }
        });
        before - analysis.functions.len()
    }

    /// Give every `bl` target that lands inside a function (not at its start) its
    /// own entry function, running from the target to the containing function's
    /// end. CodeWarrior's `_savefpr_NN` / `_restfpr_NN` are such mid-function
    /// entries; without this, calls to them hit the dispatcher's unknown-address
    /// path and silently skip saving/restoring non-volatile FPRs.
    fn add_mid_function_entries(
        analysis: &mut GhidraAnalysis,
        instructions: &[DecodedInstruction],
    ) -> usize {
        use crate::recompiler::ghidra::FunctionInfo;
        let starts: std::collections::HashSet<u32> =
            analysis.functions.iter().map(|f| f.address).collect();
        let mut ranges: Vec<(u32, u32, String)> = analysis
            .functions
            .iter()
            .map(|f| (f.address, f.address.wrapping_add(f.size.max(4)), f.name.clone()))
            .collect();
        ranges.sort();
        let mut targets = std::collections::BTreeSet::new();
        for inst in instructions {
            let raw = inst.raw;
            if raw >> 26 == 18 && raw & 1 == 1 && (raw >> 1) & 1 == 0 {
                let disp = ((raw & 0x03FF_FFFC) as i32) << 6 >> 6;
                let t = inst.address.wrapping_add(disp as u32);
                if !starts.contains(&t) {
                    targets.insert(t);
                }
            }
        }
        let mut added = 0;
        for t in targets {
            let i = ranges.partition_point(|r| r.0 <= t);
            if i == 0 {
                continue;
            }
            let (start, end, ref name) = ranges[i - 1];
            if t > start && t < end {
                analysis.functions.push(FunctionInfo {
                    address: t,
                    name: format!("{name}_at_{t:08X}"),
                    size: end - t,
                    calling_convention: "default".to_string(),
                    parameters: vec![],
                    return_type: None,
                    local_variables: vec![],
                    basic_blocks: vec![],
                });
                added += 1;
            }
        }
        analysis.functions.sort_by_key(|f| f.address);
        added
    }

    /// Word-aligned values in the data sections that point into a text section:
    /// switch jump-table entries and function pointers.
    /// Rust identifier of each recompiled function, by address (the naming
    /// `CodeGenerator::generate_function` uses).
    fn function_names(
        analysis: &GhidraAnalysis,
        codegen: &crate::recompiler::codegen::CodeGenerator,
    ) -> std::collections::HashMap<u32, String> {
        analysis
            .functions
            .iter()
            .map(|f| {
                let name = if f.name.is_empty() || f.name.starts_with("sub_") {
                    format!("func_0x{:08X}", f.address)
                } else {
                    format!("{}_{:08X}", codegen.sanitize_identifier(&f.name), f.address)
                };
                (f.address, name)
            })
            .collect()
    }

    /// Turn calls to a constant address into direct Rust calls (the dispatcher's
    /// ~3000-arm match costs a binary search per call), and after every call
    /// re-mark the caller as the running function for the sampling profiler.
    /// Only functions that were actually emitted (`pub fn NAME(`) are linked.
    pub(crate) fn link_direct_calls(code: &str, names: &std::collections::HashMap<u32, String>) -> String {
        const PAT: &str = "let _ = call_function_by_address(";
        const ARGS: &str = "u32, ctx, memory";
        let emitted: std::collections::HashSet<&str> = code
            .lines()
            .filter_map(|l| l.strip_prefix("pub fn ")?.split('(').next())
            .collect();
        let mut out = String::with_capacity(code.len() + code.len() / 8);
        let mut cur: Option<u32> = None;
        for line in code.split_inclusive('\n') {
            if let Some(name) = line.strip_prefix("pub fn ").and_then(|r| r.split('(').next()) {
                cur = name
                    .get(name.len().saturating_sub(8)..)
                    .and_then(|h| u32::from_str_radix(h, 16).ok());
            }
            let mut rest = line;
            while let Some(i) = rest.find(PAT) {
                out.push_str(&rest[..i]);
                let after = &rest[i + PAT.len()..];
                let Some(end) = after.find(");") else {
                    out.push_str(PAT);
                    rest = after;
                    continue;
                };
                let args = &after[..end];
                let direct = args
                    .strip_prefix("0x")
                    .filter(|a| a.len() == 8 + ARGS.len() && a.ends_with(ARGS))
                    .and_then(|a| u32::from_str_radix(&a[..8], 16).ok())
                    .and_then(|t| names.get(&t))
                    .filter(|n| emitted.contains(n.as_str()));
                match direct {
                    Some(n) => out.push_str(&format!("let _ = {n}(ctx, memory);")),
                    None => out.push_str(&format!("{PAT}{args});")),
                }
                if let Some(c) = cur {
                    out.push_str(&format!(" gcrecomp_core::runtime::note_return(0x{c:08X}u32);"));
                }
                rest = &after[end + 2..];
            }
            out.push_str(rest);
        }
        out
    }

    /// Rust names of the functions that are the C runtime's `setjmp` (found by
    /// their code, so names and symbols don't matter).
    fn setjmp_names(
        analysis: &GhidraAnalysis,
        codegen: &crate::recompiler::codegen::CodeGenerator,
        dol: &DolFile,
    ) -> std::collections::HashSet<String> {
        use crate::runtime::jmp::{kind, Kind};
        let words = |a: u32| -> Vec<u32> {
            (0..5u32)
                .filter_map(|i| {
                    let a = a.wrapping_add(i * 4);
                    dol.text_sections.iter().find_map(|s| {
                        let off = a.checked_sub(s.address)? as usize;
                        let b = s.data.get(off..off + 4)?;
                        Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
                    })
                })
                .collect()
        };
        let names = Self::function_names(analysis, codegen);
        let mut out = std::collections::HashSet::new();
        for f in &analysis.functions {
            match kind(&words(f.address)) {
                Some(Kind::SetJmp) => {
                    log::info!("setjmp at 0x{:08X}: longjmp back to it resumes the caller", f.address);
                    out.extend(names.get(&f.address).cloned());
                }
                Some(Kind::LongJmp) => log::info!("longjmp at 0x{:08X}", f.address),
                None => {}
            }
        }
        out
    }

    /// `longjmp` support (see `runtime::jmp`): after every call, return at once
    /// while a longjmp unwinds; a function that called `setjmp` stops the unwind
    /// when it is the target and carries on after that `setjmp` call.
    /// Nothing changes in a game without setjmp.
    pub(crate) fn add_longjmp_unwinding(code: &str, setjmps: &std::collections::HashSet<String>) -> String {
        if setjmps.is_empty() {
            return code.to_string();
        }
        const RET: &str = "return Ok(Some(ctx.gpr[3]));";
        // Per function: (return address of a setjmp call, block after it).
        let mut sites: std::collections::HashMap<String, Vec<(u32, String)>> = Default::default();
        let mut cur = String::new();
        for line in code.lines() {
            if let Some(name) = line.strip_prefix("pub fn ").and_then(|r| r.split('(').next()) {
                cur = name.to_string();
            }
            for sj in setjmps {
                let call = format!("u32; let _ = {sj}(ctx, memory);");
                let Some(i) = line.find(&call) else { continue };
                let Some(lr) = line[..i].rfind("ctx.lr = 0x").map(|j| &line[j + 11..i]) else {
                    continue;
                };
                let after = &line[i + call.len()..];
                let blk = after.find("__blk = ").and_then(|j| {
                    let r = &after[j + 8..];
                    r.find(';').map(|e| r[..e].to_string())
                });
                if let (Ok(ret), Some(blk)) = (u32::from_str_radix(lr, 16), blk) {
                    sites.entry(cur.clone()).or_default().push((ret, blk));
                }
            }
        }
        let mut out = String::with_capacity(code.len() + code.len() / 4);
        let mut check = String::new();
        let mut in_fn = false;
        for line in code.split_inclusive('\n') {
            if let Some(name) = line.strip_prefix("pub fn ").and_then(|r| r.split('(').next()) {
                in_fn = line.contains("-> Result<Option<u32>>") && name != "call_function_by_address";
                check = match sites.get(name) {
                    Some(s) => {
                        let arms: String = s
                            .iter()
                            .map(|(ret, blk)| {
                                format!(
                                    "0x{ret:08X} => {{ gcrecomp_core::runtime::jmp::landed(); __blk = {blk}; continue; }} "
                                )
                            })
                            .collect();
                        format!(
                            " if gcrecomp_core::runtime::jmp::unwinding() {{ match gcrecomp_core::runtime::jmp::target() {{ {arms}_ => {{ {RET} }} }} }}"
                        )
                    }
                    None => format!(" if gcrecomp_core::runtime::jmp::unwinding() {{ {RET} }}"),
                };
            }
            if !in_fn || !line.contains("let _ = ") {
                out.push_str(line);
                continue;
            }
            let mut rest = line;
            while let Some(i) = rest.find("let _ = ") {
                let after = &rest[i..];
                match after.find(");") {
                    Some(e) if after[..e].ends_with("ctx, memory") => {
                        out.push_str(&rest[..i + e + 2]);
                        out.push_str(&check);
                        rest = &after[e + 2..];
                    }
                    _ => {
                        out.push_str(&rest[..i + 8]);
                        rest = &after[8..];
                    }
                }
            }
            out.push_str(rest);
        }
        out
    }

    fn data_code_pointers(dol_file: &DolFile) -> std::collections::BTreeSet<u32> {
        let in_text = |v: u32| {
            v & 3 == 0
                && dol_file
                    .text_sections
                    .iter()
                    .any(|t| v >= t.address && v < t.address.wrapping_add(t.size))
        };
        let mut out = std::collections::BTreeSet::new();
        for sec in &dol_file.data_sections {
            for w in sec.data.chunks_exact(4) {
                let v = u32::from_be_bytes([w[0], w[1], w[2], w[3]]);
                if in_text(v) {
                    out.insert(v);
                }
            }
        }
        out
    }

    fn naive_function_discovery(entry: u32, instructions: &[DecodedInstruction]) -> GhidraAnalysis {
        use crate::recompiler::ghidra::FunctionInfo;
        const BLR: u32 = 0x4E80_0020; // canonical `blr` (branch to link register)

        let env_usize = |key: &str, default: usize| {
            std::env::var(key)
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(default)
        };
        // Default to the whole game; the full DOL (~14k functions / ~840k
        // instructions) compiles in ~90s. Lower these env vars to bound a quick run.
        let max_funcs = env_usize("GCRECOMP_MAX_FUNCS", 2_000_000);
        let max_instrs = env_usize("GCRECOMP_MAX_INSTRS", 20_000_000);

        let mk = |start: u32, size: u32| FunctionInfo {
            address: start,
            name: format!("sub_{:08x}", start),
            size,
            calling_convention: "default".to_string(),
            parameters: vec![],
            return_type: None,
            local_variables: vec![],
            basic_blocks: vec![],
        };

        // Scan the instruction window (from the entry, bounded).
        let scanned: Vec<&DecodedInstruction> = instructions
            .iter()
            .filter(|i| i.address >= entry)
            .take(max_instrs)
            .collect();
        if scanned.is_empty() {
            return GhidraAnalysis {
                functions: vec![],
                symbols: vec![],
                decompiled_code: std::collections::HashMap::new(),
                instructions: std::collections::HashMap::new(),
            };
        }
        let lo = scanned.first().unwrap().address;
        let hi = scanned.last().unwrap().address.wrapping_add(4);
        let in_text = |a: u32| a >= lo && a < hi;

        // Function starts (leaders): the entry, the instruction after every `blr`
        // (next function), and every `bl` call target (a called function entry).
        // Discovering call targets is what lets the boot actually call its
        // subroutines — splitting only on `blr` left most call targets unmapped.
        let mut leaders: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
        leaders.insert(lo);
        for inst in &scanned {
            let raw = inst.raw;
            if raw == BLR {
                let nxt = inst.address.wrapping_add(4);
                if in_text(nxt) {
                    leaders.insert(nxt);
                }
            }
            // bl: primary opcode 18, LK set, AA clear (relative call).
            if (raw >> 26) == 18 && (raw & 1) == 1 && (raw >> 1) & 1 == 0 {
                let disp = ((raw & 0x03FF_FFFC) as i32) << 6 >> 6;
                let tgt = inst.address.wrapping_add(disp as u32);
                if in_text(tgt) {
                    leaders.insert(tgt);
                }
            }
        }

        // Each function spans [leader, next_leader).
        let starts: Vec<u32> = leaders.into_iter().collect();
        let mut functions: Vec<FunctionInfo> = Vec::with_capacity(starts.len());
        for (i, &start) in starts.iter().enumerate() {
            if functions.len() >= max_funcs {
                break;
            }
            let end = starts.get(i + 1).copied().unwrap_or(hi);
            let size = end.wrapping_sub(start);
            if size > 0 {
                functions.push(mk(start, size));
            }
        }

        log::info!(
            "Naive discovery: {} functions from entry 0x{:08X} ({} instructions scanned, {} call targets)",
            functions.len(),
            entry,
            scanned.len(),
            starts.len(),
        );

        GhidraAnalysis {
            functions,
            symbols: vec![],
            decompiled_code: std::collections::HashMap::new(),
            instructions: std::collections::HashMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recompiler::decoder::Instruction;

    // Decode real instruction words so the test exercises the same `raw`/`address`
    // fields naive discovery keys on. 0x4E800020 = blr; 0x38000000 = a non-return.
    fn instrs(words: &[u32], base: u32) -> Vec<DecodedInstruction> {
        words
            .iter()
            .enumerate()
            .map(|(i, &w)| Instruction::decode(w, base + (i as u32) * 4).unwrap())
            .collect()
    }

    #[test]
    fn longjmp_unwinds_to_the_setjmp_caller() {
        let code = "pub fn caller_80001000(ctx: &mut CpuContext, memory: &mut MemoryManager) -> Result<Option<u32>> {\n    \
            ctx.lr = 0x80001010u32; let _ = sj_80000100(ctx, memory); gcrecomp_core::runtime::note_return(0x80001000u32); __blk = 3u32;\n    \
            ctx.lr = 0x80001020u32; let _ = call_function_by_address(ctx.gpr[12], ctx, memory); __blk = 4u32;\n}\n\
            pub fn other_80002000(ctx: &mut CpuContext, memory: &mut MemoryManager) -> Result<Option<u32>> {\n    \
            ctx.lr = 0x80002008u32; let _ = lj_80000200(ctx, memory); __blk = 1u32;\n    let _ = w32(memory, 0, 0);\n}\n";
        let setjmps: std::collections::HashSet<String> = ["sj_80000100".to_string()].into();
        let out = RecompilationPipeline::add_longjmp_unwinding(code, &setjmps);
        let caller = out.split("pub fn other").next().unwrap();
        // Both calls in the setjmp caller can land there and resume after setjmp.
        assert_eq!(caller.matches("0x80001010 => { gcrecomp_core::runtime::jmp::landed(); __blk = 3u32; continue; }").count(), 2);
        let other = out.split("pub fn other").nth(1).unwrap();
        assert!(other.contains("let _ = lj_80000200(ctx, memory); if gcrecomp_core::runtime::jmp::unwinding() { return Ok(Some(ctx.gpr[3])); }"));
        // Not a call: untouched.
        assert!(other.contains("let _ = w32(memory, 0, 0);\n"));
        // A game without setjmp is unchanged.
        assert_eq!(RecompilationPipeline::add_longjmp_unwinding(code, &Default::default()), code);
    }

    #[test]
    fn branch_stubs_into_data_are_not_functions() {
        use crate::recompiler::ghidra::FunctionInfo;
        use crate::recompiler::parser::Section;
        // .text at 0x80003000: a real function, a stub to it, a stub to .data.
        let mut text = vec![0u8; 0x20];
        text[0..4].copy_from_slice(&0x4E80_0020u32.to_be_bytes()); // blr
        let b = |from: u32, to: u32| 0x4800_0000u32 | (to.wrapping_sub(from) & 0x03FF_FFFC);
        text[8..12].copy_from_slice(&b(0x8000_3008, 0x8000_3000).to_be_bytes());
        text[12..16].copy_from_slice(&b(0x8000_300C, 0x8020_0000).to_be_bytes());
        let dol = DolFile {
            text_sections: vec![Section { offset: 0, address: 0x8000_3000, size: 0x20, data: text, executable: true }],
            data_sections: vec![Section { offset: 0, address: 0x8020_0000, size: 0x10, data: vec![0; 0x10], executable: false }],
            bss_address: 0,
            bss_size: 0,
            entry_point: 0x8000_3000,
            path: String::new(),
        };
        let f = |address: u32| FunctionInfo {
            address,
            name: format!("fn_{address:08X}"),
            size: 4,
            calling_convention: "default".into(),
            parameters: vec![],
            return_type: None,
            local_variables: vec![],
            basic_blocks: vec![],
        };
        let mut a = GhidraAnalysis {
            functions: vec![f(0x8000_3000), f(0x8000_3008), f(0x8000_300C)],
            symbols: vec![],
            decompiled_code: HashMap::new(),
            instructions: HashMap::new(),
        };
        assert_eq!(RecompilationPipeline::drop_data_branch_stubs(&mut a, &dol), 1);
        let left: Vec<u32> = a.functions.iter().map(|f| f.address).collect();
        assert_eq!(left, vec![0x8000_3000, 0x8000_3008]);
    }

    #[test]
    fn extra_symbol_files_never_split_a_listed_function() {
        let dir = std::env::temp_dir().join(format!("gcr-syms-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("symbols.txt");
        let b = dir.join("new_functions.txt");
        std::fs::write(&a, "Reset = .text:0x800A83BC; // type:function size:0x70\n").unwrap();
        std::fs::write(
            &b,
            "fn_800A83C0 = .text:0x800A83C0; // type:function size:0x1C\n\
             fn_80003800 = .text:0x80003800; // type:function size:0x34\n",
        )
        .unwrap();
        let got = RecompilationPipeline::symbol_function_discovery(&format!("{};{}", a.display(), b.display())).unwrap();
        let addrs: Vec<u32> = got.functions.iter().map(|f| f.address).collect();
        assert_eq!(addrs, vec![0x8000_3800, 0x800A_83BC]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ar_patches_apply_only_named_cheats() {
        use crate::recompiler::parser::Section;
        let sec = |address: u32, executable: bool| Section {
            offset: 0,
            address,
            size: 0x100,
            data: vec![0; 0x100],
            executable,
        };
        let mut dol = DolFile {
            text_sections: vec![sec(0x8000_3000, true)],
            data_sections: vec![sec(0x8034_0000, false)],
            bss_address: 0,
            bss_size: 0,
            entry_point: 0x8000_3000,
            path: String::new(),
        };
        let ini = "[ActionReplay]\n$Wide\n04340010 3FAF0000\n$Fast\n04003008 60000000\n\
                   04500000 12345678\n[Other]\n04003000 DEADBEEF\n";
        let n = RecompilationPipeline::apply_ar_patches(&mut dol, ini, "fast, wide");
        // Two in-range writes; the BSS address and the [Other] section are skipped.
        assert_eq!(n, 2);
        assert_eq!(&dol.data_sections[0].data[0x10..0x14], &[0x3F, 0xAF, 0, 0]);
        assert_eq!(&dol.text_sections[0].data[8..12], &[0x60, 0, 0, 0]);
        assert_eq!(&dol.text_sections[0].data[0..4], &[0, 0, 0, 0]);
    }

    #[test]
    fn naive_discovery_splits_on_blr_from_entry() {
        const NOP: u32 = 0x3800_0000;
        const BLR: u32 = 0x4E80_0020;
        // 0x100..: [pre-entry junk] | f1: nop,nop,blr | f2: nop,blr
        let words = [NOP, NOP, /* entry@0x108 */ NOP, NOP, BLR, NOP, BLR];
        let is = instrs(&words, 0x100);
        let entry = 0x108;

        let a = RecompilationPipeline::naive_function_discovery(entry, &is);

        assert_eq!(a.functions.len(), 2, "two blr-delimited functions");
        assert_eq!(
            a.functions[0].address, 0x108,
            "first function starts at entry"
        );
        assert_eq!(a.functions[0].size, 12, "f1 = 3 instrs (nop,nop,blr)");
        assert_eq!(a.functions[1].address, 0x114);
        assert_eq!(a.functions[1].size, 8, "f2 = 2 instrs (nop,blr)");
    }

    #[test]
    fn naive_discovery_closes_trailing_function_without_blr() {
        const NOP: u32 = 0x3800_0000;
        let is = instrs(&[NOP, NOP, NOP], 0x200);
        let a = RecompilationPipeline::naive_function_discovery(0x200, &is);
        assert_eq!(a.functions.len(), 1);
        assert_eq!(
            a.functions[0].size, 12,
            "no blr -> one function spanning all 3"
        );
    }
}

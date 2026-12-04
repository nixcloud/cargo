mod asserts;
mod download;
mod git_store;
mod deps;
mod tests;
pub mod nix_files;
pub mod nix_code;
pub mod nix_build_runner;
mod templates;

use cargo_util::ProcessBuilder;
use crate::core::shell::Verbosity;
use indoc::indoc;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::fs;

use asserts::assert_escapes;
use deps::{Dependencies, handle_dynamic_crate_aspects};
use nix_files::{create_nix_filepath, write_nix_file};
use nix_code::{IndentationExt, bins_in_store, cargo_crate_info, create_nix_name, relative_env_values, generate_environment_variables, generate_unpack_phase, generate_src};
use crate::core::compiler::nix_build::nix_build_runner::NixBuild;
pub use crate::core::compiler::nix_build::nix_build_runner::gc_roots::BuildOutputs;
use crate::core::compiler::nix_build::nix_files::ensure_garbage_collected_directory;
use crate::core::compiler::unit_graph::UnitGraph;
use crate::core::compiler::Unit;
use crate::core::compiler::{BuildContext, BuildRunner, CompileMode, FileFlavor};
use crate::core::workspace::Workspace;
use crate::core::TargetKind;
use crate::util::{CargoResult, Filesystem, GlobalContext};

#[derive(Clone, Debug)]
pub struct NixBuildOptions {
    pub out_dir: PathBuf,
    /// `None`: the workspace's path crates are taken from `project_root`, a local directory (relative to
    /// `out_dir` by default, overridable when importing the build system, e.g. via IFD).
    pub remote_src: Option<RemoteSrc>,
}

/// Tarball the workspace's path crates are fetched from (`--url`/`--hash`).
#[derive(Clone, Debug)]
pub struct RemoteSrc {
    pub url: String,
    pub hash: String,
}

#[derive(Debug)]
struct DefaultNixEntry {
    name: String,
    rel_file_path: PathBuf,
    is_root: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub enum NixNameMode {
    AttributeName,
    FileName,
}

pub fn kind_string(tk: &TargetKind) -> String {
    match tk {
        TargetKind::Lib(_) => {
            "".to_string() // default, so we leave it empty
        }
        TargetKind::ExampleLib(_) => "-example_lib".to_string(),
        TargetKind::Bin => "-bin".to_string(),
        TargetKind::CustomBuild => "-script_build".to_string(),
        TargetKind::Test => "-test".to_string(),
        TargetKind::Bench => "-bench".to_string(),
        TargetKind::ExampleBin => "-example_bin".to_string(),
    }
}

pub fn mode_string(mode: &CompileMode) -> &str {
    match mode {
        CompileMode::Test => "-test",
        CompileMode::Build => "", // default, so we leave it empty
        CompileMode::Check { test: _ } => "-check",
        CompileMode::Bench => "-bench",
        CompileMode::Doc { deps: _, json: _ } => "-doc",
        CompileMode::Doctest => "-doc_test",
        CompileMode::Docscrape => "-doc_scrape",
        CompileMode::RunCustomBuild => "_run",
    }
}


// FIXME refactor this, we probably can use CompileMode::Build instead now
#[derive(Debug, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
enum CrateBuildType {
    LibBuild,
    ScriptBuild,
    ScriptBuildRun,
    BinBuild,
    /// a test harness (`cargo test`): unit tests of a lib, bin, example or bench, or an integration test
    TestBuild,
    /// an example binary, built by `cargo test` (and `cargo build --examples`)
    ExampleBuild,
    Other,
}

fn crate_build_type(unit: &Unit) -> CrateBuildType {
    let target_kind: &TargetKind = unit.target.kind();
    let compile_mode: CompileMode = unit.mode;

    if compile_mode == CompileMode::Test {
        CrateBuildType::TestBuild
    } else if compile_mode == CompileMode::Build && *target_kind == TargetKind::ExampleBin {
        CrateBuildType::ExampleBuild
    } else if compile_mode == CompileMode::Build && matches!(*target_kind, TargetKind::Lib(_)) {
        CrateBuildType::LibBuild
    } else if compile_mode == CompileMode::Build && *target_kind == TargetKind::CustomBuild {
        CrateBuildType::ScriptBuild
    } else if compile_mode == CompileMode::RunCustomBuild && *target_kind == TargetKind::CustomBuild
    {
        CrateBuildType::ScriptBuildRun
    } else if compile_mode == CompileMode::Build && *target_kind == TargetKind::Bin {
        CrateBuildType::BinBuild
    } else {
        CrateBuildType::Other
    }
}

struct SymlinkedTargets {
    attribute_name: String,
    script: String,
}

pub struct NixBuildRunner {}

impl<'a, 'gctx> NixBuildRunner {
    /// Generates the build system and builds it; returns its outputs, or `None` if it was only written
    /// (write-nix-buildsystem).
    pub fn build(build_runner: &BuildRunner<'a, 'gctx>) -> CargoResult<Option<BuildOutputs>> {
        let generation_start = std::time::Instant::now();
        let bcx: &BuildContext<'a, 'gctx> = &build_runner.bcx;
        let keep_going: bool = bcx.build_config.keep_going;
        let workspace: &Workspace<'gctx> = build_runner.bcx.ws;
        let gctx: &'gctx GlobalContext = bcx.gctx;

        let unit_graph: &UnitGraph = &bcx.unit_graph;
        let relative_env = relative_env_values(gctx, workspace.root())?;
        gctx.shell().verbose(|s| relative_env.unavailable.iter().try_for_each(|message| s.note(message)))?;
        
        // FIXME is this limitation required? can't we just support all profiles?
        let requested_profile = if build_runner.bcx.build_config.requested_profile == "release" {
            "release"
        } else {
            "debug"
        };

        let mut visited_units = BTreeSet::new();
        let mut all_nodes: Vec<DefaultNixEntry> = Vec::new();
        let all_units_with_process_builder: Vec<(ProcessBuilder, Unit)> =
            build_runner.raw_process_builder.lock().unwrap().clone();

        let mut symlinked_targets: Vec<SymlinkedTargets> = vec![];
        // derivation names of the generated units and their helpers (target.nix, default.nix), for logone
        let mut unit_drv_names: HashSet<String> =
            HashSet::from([
                "create-symlinks",
                "rustc-linker-arguments-dir",
                "cargo-libnix-retained-paths-units-crates-toolchain-deps",
            ].map(String::from));

        let write_nix_buildsystem_options: Option<NixBuildOptions> = gctx.write_nix_buildsystem_options.borrow().unwrap_or(&None).clone();
        let nix_base_dir: Filesystem = match write_nix_buildsystem_options {
            Some(ref write_nix_buildsystem_options) => {
                if requested_profile != "release" {
                    gctx.shell()
                        .status(
                            "write-nix-buildsystem",
                            format!("\x1b[33mWarning\x1b[0m: requested_profile is '{}', not 'release'.", requested_profile).trim(),
                        )
                        .unwrap();
                }
                crate::util::Filesystem::new(write_nix_buildsystem_options.out_dir.clone())
            },
            None => {
                // files in target/nix should created if new, update if existent and deleted if not used anymore
                let target_dir: Filesystem = workspace.target_dir();
                // `cargo test` builds other units (test harnesses, dev-dependencies) than `cargo build`: with a
                // build system and GC roots of its own, neither deletes the store paths of the other
                let dir_name = if bcx.build_config.mode.is_any_test() { "nix-test" } else { "nix" };
                target_dir.join(requested_profile).join(dir_name)
            }
        };

        let nix_base_dir_path = nix_base_dir.clone().into_path_unlocked();
        ensure_garbage_collected_directory(&nix_base_dir_path)?;

        let nix_derivations_dir = nix_base_dir.join("derivations");
        nix_derivations_dir.create_dir()?;

        gctx.shell()
            .status(
                "Nix",
                format!(
                    "Creating nix build system for {} cargo units.",
                    all_units_with_process_builder.len()
                ),
            )
        .unwrap();

        let lib_build_targets = deps::lib_build_targets(&all_units_with_process_builder, unit_graph);

        // by reference: a clone of the list copies each unit's process builder (args, env)
        for (process_builder, unit) in &all_units_with_process_builder {
            let unit = unit.clone();
            if visited_units.contains(&unit) {
                continue;
            }
            visited_units.insert(unit.clone());
            let pkg = unit.pkg.package_id();
            let is_root: bool = workspace.members().any(|member| member.package_id() == pkg);
            let is_run_custom_build: bool = unit.mode == CompileMode::RunCustomBuild;
            let crate_name: String = pkg.name().to_string();
            let crate_version: String = pkg.version().to_string();
            let nix_attribute_name: String =
                create_nix_name(&unit, build_runner, NixNameMode::AttributeName, false);
            gctx.shell()
                .verbose(|s| s.status("Generating", &nix_attribute_name))?;
            // the drv name is the attribute name (rustc-call.nix)
            unit_drv_names.insert(nix_attribute_name.clone());

            // let s = format!("unit.profile.incremental: {} {:?}", &nix_attribute_name, unit.profile.incremental);
            // println!("{s}");

            let src: String = generate_src(&unit, &crate_name, &crate_version, &gctx, &write_nix_buildsystem_options)?;

            let deps: Dependencies = deps::create_unit_dependencies(
                &unit,
                &crate_name,
                &crate_version,
                unit_graph,
                build_runner,
                &lib_build_targets,
                &workspace,
            );

            if is_run_custom_build {
                Self::process_script_build_run(
                    &workspace,
                    &unit,
                    crate_name,
                    crate_version,
                    nix_attribute_name,
                    &process_builder,
                    is_root,
                    &mut all_nodes,
                    build_runner,
                    &relative_env.values,
                    &deps,
                    &nix_derivations_dir,
                    &src,
                )?
            } else {
                Self::process_unit(
                    &workspace,
                    &unit,
                    crate_name,
                    crate_version,
                    nix_attribute_name,
                    &process_builder,
                    is_root,
                    &mut all_nodes,
                    build_runner,
                    &relative_env.values,
                    &deps,
                    &nix_derivations_dir,
                    &mut symlinked_targets,
                    &requested_profile,
                    &src
                )?
            }
        }

        // cargo_build_caller.nix //////////////////////////////////////////////////////////////////////////////////
        gctx.shell()
            .verbose(|s| s.status("Generating", "cargo_build_caller.nix"))?;
        // default of cargo_build_caller.nix's `project_root` argument, the directory path crates are built from
        let project_root: String = match &write_nix_buildsystem_options {
            // exported with --url/--hash: sources are fetched; it only holds the Cargo.dependencies.nix copy
            Some(NixBuildOptions { remote_src: Some(_), .. }) => ".".to_string(),
            // exported for the local checkout: the workspace root, relative to --out-dir
            Some(NixBuildOptions { remote_src: None, .. }) => {
                relative_nix_path(&nix_base_dir_path, workspace.root())?
            }
            // build system used in normal 'CARGO_BACKEND=nix cargo build', in target/<profile>/nix
            None => "../../..".to_string(),
        };

        // the --target triples (cross compiling): cargo_build_caller.nix adds the std of each to the rustc
        let mut targets: Vec<String> = Vec::new();
        for kind in &bcx.build_config.requested_kinds {
            if let crate::core::compiler::CompileKind::Target(t) = kind {
                let triple = t.rustc_target().to_string();
                if triple.ends_with(".json") {
                    anyhow::bail!("nix mode: a target spec file ({triple}) has no std from fenix, use a target triple");
                }
                if !targets.contains(&triple) {
                    targets.push(triple);
                }
            }
        }

        let rendered = templates::render(
            templates::CARGO_BUILD_CALLER,
            &serde_json::json!({
                "project_root": project_root,
                "targets": targets,
            }),
        )?;

        let cargo_build_caller_path = nix_base_dir
            .clone()
            .join("cargo_build_caller.nix")
            .into_path_unlocked();
        let mut file = File::create(&cargo_build_caller_path)?;
        write!(file, "{}", rendered)?;

        // build_rs_libnix.nix //////////////////////////////////////////////////////////////////////////////////
           
        gctx.shell().verbose(|s| s.status("Generating", "build_rs_libnix.nix"))?;

        let rendered = templates::render(
            templates::BUILD_RS_LIBNIX,
            &serde_json::json!({}),
        )?;

        let build_rs_libnix_path = nix_derivations_dir
            .clone()
            .join("build_rs_libnix.nix")
            .into_path_unlocked();
        let mut file = File::create(&build_rs_libnix_path)?;
        write!(file, "{}", rendered)?;

        // default.nix //////////////////////////////////////////////////////////////////////////////////
        gctx.shell()
            .verbose(|s| s.status("Generating", "default.nix"))?;

        all_nodes.sort_by(|a, b| a.name.cmp(&b.name));
        let nix_packages_deps = all_nodes
            .iter()
            .filter(|entry| !entry.is_root)
            .map(|entry| {
                format!(
                    "      {} = callPackage' ./{} {{ }};",
                    entry.name,
                    &entry.rel_file_path.display()
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        // Render default_nix_packages as `name = callPackage' ./relative_path {};`
        let nix_packages_root = all_nodes
            .iter()
            .filter(|entry| entry.is_root)
            .map(|entry| {
                format!(
                    "    {} = callPackage' ./{} {{ }};",
                    entry.name,
                    &entry.rel_file_path.display()
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        let rendered = templates::render(
            templates::DEFAULT,
            &serde_json::json!({
                "nix_packages_root": nix_packages_root,
                "nix_packages_deps": nix_packages_deps,
            }),
        )?;

        // nix/default.nix //////////////////////////////////////////////////////////////////////////////////
        gctx.shell()
            .verbose(|s| s.status("Generating", "nix/default.nix"))?;
        let default_nix_path = nix_derivations_dir
            .clone()
            .join("default.nix")
            .into_path_unlocked();
        let mut file = File::create(default_nix_path)?;
        write!(file, "{}", rendered)?;

        // target.nix //////////////////////////////////////////////////////////////////////////////////
        gctx.shell()
            .verbose(|s| s.status("Generating", "nix/target.nix"))?;
        let mut function_arguments_ = symlinked_targets
            .iter()
            .map(|t| t.attribute_name.clone())
            .collect::<Vec<String>>();
        let mut function_arguments: Vec<String> = vec!["pkgs".to_string()];
        function_arguments.append(&mut function_arguments_);

        let targets = symlinked_targets
            .iter()
            .map(|t| {
                t.script
                .indentation(2)
            })
            .collect::<Vec<String>>()
            .join("\n");

        let rendered = templates::render(
            templates::TARGET,
            &serde_json::json!({
                "function_arguments": function_arguments.join(", "),
                "targets": targets,
            }),
        )?;
        let target_path = nix_derivations_dir
            .clone()
            .join("target.nix")
            .into_path_unlocked();
        let mut file = File::create(target_path)?;
        write!(file, "{}", rendered)?;
        let generated = generation_start.elapsed();
        gctx.shell()
            .status("Nix", format!("Created nix build system in {:.1}s", generated.as_secs_f64()))?;

        if write_nix_buildsystem_options.is_none() {
            let jobs = bcx.build_config.jobs;
            let target_dir = workspace.target_dir().into_path_unlocked();
            // the root units without versions and hashes: rebuilding the same selection after an edit or a
            // dependency update replaces its GC roots, another selection (`cargo run --bin a`) gets its own
            let mut selection: Vec<String> = bcx
                .roots
                .iter()
                .map(|u| {
                    let features = u.features.iter().map(|f| f.as_str()).collect::<Vec<_>>().join(",");
                    let kind = match u.kind {
                        crate::core::compiler::CompileKind::Host => "host".to_string(),
                        crate::core::compiler::CompileKind::Target(t) => t.short_name().to_string(),
                    };
                    format!(
                        "{} {} {} {:?} {kind} [{features}]",
                        u.pkg.name(),
                        u.target.kind().description(),
                        u.target.name(),
                        u.mode
                    )
                })
                .collect();
            selection.sort();
            selection.dedup();
            let selection = selection.join("\n") + "\n";
            let result =
                NixBuild::build(nix_base_dir, &gctx, keep_going, jobs, unit_drv_names, &target_dir, &selection, generated);
            // below the errors, which logone has printed by now; with --verbose they were at the start already
            if result.is_err() && gctx.shell().verbosity() != Verbosity::Verbose {
                for message in &relative_env.unavailable {
                    gctx.shell().note(message)?;
                }
            }
            return result.map(Some);
        } else if write_nix_buildsystem_options.as_ref().is_some_and(|o| o.remote_src.is_none()) {
            // project_root is the workspace itself, so its Cargo.dependencies.nix is used in place
            gctx.shell().status(
                "write-nix-buildsystem",
                format!(
                    "Successfully exported build system to '{}', building from '{}'.",
                    nix_base_dir.display(),
                    workspace.root().display()
                ),
            )?;
        } else {
            let target_path: PathBuf = nix_base_dir
                .clone()
                .join("Cargo.dependencies.nix")
                .into_path_unlocked();
            match fs::copy("Cargo.dependencies.nix", target_path) {
                Ok(_) => {
                    let _ = gctx.shell().status("write-nix-buildsystem","Copied Cargo.dependencies.nix to out_dir");
                },
                Err(e) => {
                    gctx.shell().status(
                        "write-nix-buildsystem",
                        format!(
                            "Failed to copy Cargo.dependencies.nix to out_dir: {}",
                            e
                        ),
                    ).ok();
                }
            };
            gctx.shell()
            .status(
                    "write-nix-buildsystem",
                    format!(
                        "Successfully exported build system to '{}'.",
                        nix_base_dir.display()
                    ).trim(),
                )
            .unwrap();
        }
        Ok(None)
    }

    fn process_script_build_run(
        workspace: &Workspace<'gctx>,
        unit: &Unit,
        crate_name: String,
        crate_version: String,
        nix_attribute_name: String,
        process_builder: &ProcessBuilder,
        is_root: bool,
        all_nodes: &mut Vec<DefaultNixEntry>,
        build_runner: &BuildRunner<'a, 'gctx>,
        relative_env: &HashMap<String, String>,
        deps: &Dependencies,
        nix_derivations_dir: &Filesystem,
        src: &String,
    ) -> CargoResult<()> {
        let parent_full_name = match &deps.rust_crate_parent {
            Some(val) => val.nix_attribute_name.clone(),
            None => {
                println!("deps.rust_crate_parent must not be empty as we are in process_script_build_run!");
                std::process::abort(); // FIXME rewrite with proper error
            }
        };

        let unpack_phase: String = generate_unpack_phase(&unit, &crate_name, &crate_version)?;

        let file_name: String = create_nix_name(unit, build_runner, NixNameMode::FileName, false);
        let (rel_file_path, file_path) =
            create_nix_filepath(&nix_derivations_dir, &file_name, is_root)?;

        let environment_variables: String =
            generate_environment_variables(workspace, unit, process_builder, build_runner, relative_env)?;

        let phases: Vec<&str> = vec!["unpackPhase", "buildPhase"];

        let mut rustc_arguments: Vec<String> = vec![];
        rustc_arguments.push(
            format!(indoc! {
            r#"
                rustc_arguments="";
            "#})
            .to_string()
            .indentation(2),
        );

        // relative to the build system's directory (target/<profile>/nix or --out-dir): an absolute path would be
        // part of the derivation, so the same crate's run (and everything depending on it) would be another
        // derivation in each project and target directory
        let filename_notice_build_script_build = format!(
            "There was an error executing build_script_build in file: '{}':",
            Path::new("derivations").join(&rel_file_path).display()
        );
        let filename_notice_build_parser = format!(
            "There was an error executing build_parser in file: '{}':",
            Path::new("derivations").join(&rel_file_path).display()
        );

        let command_line: String = templates::render(
            templates::BUILD_SCRIPT_RUN_COMMAND_LINE,
            &serde_json::json!({
                "parent_full_name": parent_full_name,
                "nix_attribute_name": nix_attribute_name,
                "filename_notice_build_script_build": filename_notice_build_script_build,
                "filename_notice_build_parser": filename_notice_build_parser,
            }),
        )?;

        let default_function_arguments: Vec<String> =
            vec!["pkgs", "fn", "cargo", "rustc", "deps", "project_root"]
                .iter()
                .map(|m| m.to_string())
                .collect();
        let root_deps: Vec<String> = deps
            .all_deps
            .iter()
            .filter(|dep| dep.is_root)
            .map(|m| m.nix_attribute_name.clone())
            .collect();
        let function_arguments: Vec<String> = [default_function_arguments, root_deps].concat();

        let additional_build_phase_arguments = handle_dynamic_crate_aspects(unit, &deps);

        let rendered = templates::render(
            templates::RUSTC_CALL,
            &serde_json::json!({
                "function_arguments": function_arguments.join(", "),
                "nix_attribute_name": nix_attribute_name,
                "cargo_crate_info": cargo_crate_info(unit, build_runner)?,
                "nix_phases": phases.join(" "),
                "change_directory": "cd $CARGO_MANIFEST_DIR",
                "crate_name": crate_name,
                "crate_version": crate_version,
                "src": src,
                "unpack_phase": unpack_phase,
                "rust_crate_libraries": deps.rust_crate_libraries.iter().map(|m|m.nix_attribute_name.clone()).collect::<Vec<String>>().join(" "),
                "rust_crate_parent": deps.rust_crate_parent.iter().map(|m|m.nix_attribute_name.clone()).collect::<Vec<String>>().join(" "),
                "rust_script_build_run": deps.rust_script_build_run.iter().map(|m|m.nix_attribute_name.clone()).collect::<Vec<String>>().join(" "),
                "environment_variables": environment_variables,
                "additional_build_phase_arguments": additional_build_phase_arguments.join("\n"),
                "command_line": command_line,
            }),
        )?;

        write_nix_file(file_path, &rendered)?;

        all_nodes.push(DefaultNixEntry {
            name: create_nix_name(unit, build_runner, NixNameMode::AttributeName, false), // refactor into nix_attribute_name?
            rel_file_path,
            is_root,
        });

        Ok(())
    }

    fn process_unit(
        workspace: &Workspace<'gctx>,
        unit: &Unit,
        crate_name: String,
        crate_version: String,
        nix_attribute_name: String,
        process_builder: &ProcessBuilder,
        is_root: bool,
        all_nodes: &mut Vec<DefaultNixEntry>,
        build_runner: &BuildRunner<'a, 'gctx>,
        relative_env: &HashMap<String, String>,
        deps: &Dependencies,
        nix_derivations_dir: &Filesystem,
        symlinked_targets: &mut Vec<SymlinkedTargets>,
        _requested_profile: &str,
        src: &String,
    ) -> CargoResult<()> {
        // println!("unit.target: {:?}", unit.target);
        // println!(
        //     "<<<<<<<<<<<<<<<<<<<<<< rustc {nix_attribute_name} <<<<<<<<<<<<<<<<<<<<<<",
        // );
        // //println!("{:#?}", process_builder);
        // println!("{:#?}", unit);
        // println!(">>>>>>>>>>>>>>>>>>>>>> /rustc >>>>>>>>>>>>>>>>>>>>>>\n");

        // let mut rust_crate_libraries: Vec<String> = vec![];

        let unpack_phase: String = generate_unpack_phase(&unit, &crate_name, &crate_version)?;

        let environment_variables: String =
            generate_environment_variables(workspace, unit, process_builder, build_runner, relative_env)?;

        let process_builder = process_builder
            .get_args()
            .map(|arg| {
                let arg_str = arg.to_string_lossy();
                if arg_str.starts_with('-') {
                    format!(" \\\n        {}", arg_str)
                } else {
                    format!(" {}", arg_str)
                }
            })
            .collect::<String>();

        let create_symlink = if crate_build_type(&unit) == CrateBuildType::ScriptBuild {
            let meta = build_runner.files().metadata(&unit);
            let hash: String = meta.unit_id().to_string();

            format!(
                indoc! {r#"
                    ln -s $OUT_DIR/"$CARGO_CRATE_NAME"-{} $OUT_DIR/build_script_build
                "#},
                hash
            )
            .to_string()
            .indentation(3)
        } else {
            "".to_string()
        };

        let command_line: String = templates::render(
            templates::RUSTC_COMMAND_LINE,
            &serde_json::json!({
                "process_builder": assert_escapes(&process_builder),
                "nix_attribute_name": nix_attribute_name,
                "create_symlink": create_symlink,
                "crate_name": crate_name,
            }),
        )?;

        let default_function_arguments: Vec<String> = vec!["fn", "pkgs", "rustc", "cargo", "deps", "project_root"]
            .iter()
            .map(|m| m.to_string())
            .collect();
        let root_deps: Vec<String> = deps
            .all_deps
            .iter()
            .filter(|dep| dep.is_root)
            .map(|m| m.nix_attribute_name.clone())
            .collect();
        let function_arguments: Vec<String> = [default_function_arguments, root_deps].concat();

        let mut additional_build_phase_arguments = handle_dynamic_crate_aspects(unit, &deps);
        // tests find the binaries of their package next to themselves (`snapbox::cmd::cargo_bin`,
        // `assert_cmd`'s `cargo_bin`, which look beside `current_exe()`); that is the store path of the test
        if crate_build_type(&unit) == CrateBuildType::TestBuild {
            for (name, file) in bins_in_store(unit, build_runner) {
                additional_build_phase_arguments.push(format!("      ln -s {file} $out/{name}"));
            }
        }

        let mut phases: Vec<&str> = vec!["unpackPhase", "buildPhase"];
        let mut append: Vec<String> = vec![];

        if is_root && crate_build_type(&unit) == CrateBuildType::BinBuild {
            // $out/bin/<name>: the file rustc wrote, `<name>-<hash>` or `<name>-<hash>.wasm` (wasm32)
            let binary_name: String = unit.target.name().to_string();
            let file = build_runner
                .outputs(unit)?
                .iter()
                .find(|o| o.flavor == FileFlavor::Normal)
                .and_then(|o| o.path.file_name().map(|f| f.to_string_lossy().into_owned()))
                .unwrap_or_else(|| format!("{}-{}", unit.target.crate_name(), build_runner.files().metadata(&unit).unit_id()));
            phases.push("installPhase");
            append.push(
                format!(
                    indoc! {r#"
                      installPhase = ''
                        mkdir $out/bin
                        ln -s $out/{} $out/bin/{}
                      '';
                "#},
                    file, binary_name
                )
                .to_string()
                .indentation(4),
            );
        }
        if is_root
            && matches!(
                crate_build_type(&unit),
                CrateBuildType::BinBuild | CrateBuildType::LibBuild | CrateBuildType::TestBuild | CrateBuildType::ExampleBuild
            )
        {
            // the links legacy mode writes, from the paths cargo computes (`OutputFile`): with the triple directory of
            // a --target build (target/wasm32-unknown-unknown/debug/app.wasm), the platform's prefix and extension
            // (cdylib: libfoo.so, foo.wasm; staticlib: libfoo.a), without the hash. The file in the unit's output has
            // the name rustc wrote in deps/. Tests have no `hardlink`: `cargo test` runs them from deps/
            let attribute_name = create_nix_name(unit, build_runner, NixNameMode::AttributeName, false);
            let target_dir = workspace.target_dir().into_path_unlocked();
            let is_test_or_example =
                matches!(crate_build_type(&unit), CrateBuildType::TestBuild | CrateBuildType::ExampleBuild);
            let mut script = String::new();
            for output in build_runner.outputs(unit)?.iter() {
                let dst = match (&output.hardlink, is_test_or_example) {
                    (Some(link), _) => link,
                    (None, true) if output.flavor == FileFlavor::Normal => &output.path,
                    (None, _) => continue,
                };
                let Ok(dst) = dst.strip_prefix(&target_dir) else { continue };
                let file = output.path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
                let parent = dst.parent().unwrap_or(Path::new(""));
                script.push_str(&format!(
                    indoc! {r#"
                        if [ -e ${{{attr}}}/{file} ]; then
                          mkdir -p "$1/{parent}"
                          ln -sfn ${{{attr}}}/{file} "$1/{dst}"
                        fi
                    "#},
                    attr = attribute_name,
                    file = file,
                    parent = parent.display(),
                    dst = dst.display(),
                ));
            }
            symlinked_targets.push(SymlinkedTargets { attribute_name, script });
        }

        let rendered = templates::render(
            templates::RUSTC_CALL,
            &serde_json::json!({
                "function_arguments": function_arguments.join(", "),
                "nix_attribute_name": create_nix_name(unit, build_runner, NixNameMode::AttributeName, false),
                "is_bin": unit.target.is_bin(),
                "cargo_crate_info": cargo_crate_info(unit, build_runner)?,
                "nix_phases": phases.join(" "),
                "crate_name": crate_name,
                "crate_version": crate_version,
                "src": src,
                "unpack_phase": unpack_phase,
                "change_directory": "",
                "rust_crate_libraries": deps.rust_crate_libraries.iter().map(|m|m.nix_attribute_name.clone()).collect::<Vec<String>>().join(" "),
                "rust_crate_parent": deps.rust_crate_parent.iter().map(|m|m.nix_attribute_name.clone()).collect::<Vec<String>>().join(" "),
                "rust_script_build_run": deps.rust_script_build_run.iter().map(|m|m.nix_attribute_name.clone()).collect::<Vec<String>>().join(" "),
                "environment_variables": environment_variables,
                "additional_build_phase_arguments": additional_build_phase_arguments.join("\n"),
                "command_line": command_line.indentation(6),
                "append": append.join("\n"),
            }),
        )?;
        let file_name: String = create_nix_name(unit, build_runner, NixNameMode::FileName, false);
        let (rel_file_path, file_path) =
            create_nix_filepath(&nix_derivations_dir, &file_name, is_root)?;
        write_nix_file(file_path, &rendered)?;

        all_nodes.push(DefaultNixEntry {
            name: create_nix_name(unit, build_runner, NixNameMode::AttributeName, false),
            rel_file_path,
            is_root,
        });
        Ok(())
    }
}

/// `to` relative to `from` as a nix path literal without trailing slash (`..`, `../..`, `./sub`), so the
/// exported build system keeps working when the project is moved or checked out elsewhere.
fn relative_nix_path(from: &std::path::Path, to: &std::path::Path) -> CargoResult<String> {
    let (from, to) = (fs::canonicalize(from)?, fs::canonicalize(to)?);
    let rel = pathdiff::diff_paths(&to, &from)
        .ok_or_else(|| anyhow::format_err!("no relative path from {} to {}", from.display(), to.display()))?;
    let rel = rel.to_str().ok_or_else(|| anyhow::format_err!("non-UTF-8 path {}", rel.display()))?;
    if rel.contains(|c: char| c.is_whitespace() || c == '"' || c == '$') {
        anyhow::bail!("the path from {} to {} can't be a nix path literal: `{rel}`", from.display(), to.display());
    }
    Ok(match rel {
        "" => ".".to_string(),
        r if r.starts_with("..") => r.to_string(),
        r => format!("./{r}"),
    })
}

/// `--message-format=json`: what the job queue writes in legacy mode, which doesn't run in nix mode. A
/// `compiler-artifact` per root unit, with the files `create-symlinks` linked into the target directory (trunk and
/// wasm-pack read the `.wasm` from it), and `build-finished`. Not yet: the units of dependencies and the rustc
/// diagnostics (`compiler-message`).
pub fn emit_json_messages(build_runner: &BuildRunner<'_, '_>, success: bool) -> CargoResult<()> {
    use crate::util::machine_message::{self, Message};
    use cargo_util_schemas::manifest::TomlDebugInfo;

    if !build_runner.bcx.build_config.emit_json() {
        return Ok(());
    }
    let mut messages = Vec::new();
    if success {
        for unit in build_runner.bcx.roots.iter() {
            let outputs = build_runner.outputs(unit)?;
            // like legacy mode: the link in the target directory, or the file in deps/ if there is none (tests)
            let filenames: Vec<PathBuf> =
                outputs.iter().map(|o| o.bin_dst().clone()).filter(|p| p.exists()).collect();
            let executable = (unit.mode.generates_executable() && (unit.target.is_executable() || unit.mode.is_any_test()))
                .then(|| outputs.iter().find(|o| o.flavor == FileFlavor::Normal).map(|o| o.bin_dst().clone()))
                .flatten();
            let profile = &unit.profile;
            let debuginfo = match profile.debuginfo.into_inner() {
                TomlDebugInfo::None => machine_message::ArtifactDebuginfo::Int(0),
                TomlDebugInfo::Limited => machine_message::ArtifactDebuginfo::Int(1),
                TomlDebugInfo::Full => machine_message::ArtifactDebuginfo::Int(2),
                TomlDebugInfo::LineDirectivesOnly => machine_message::ArtifactDebuginfo::Named("line-directives-only"),
                TomlDebugInfo::LineTablesOnly => machine_message::ArtifactDebuginfo::Named("line-tables-only"),
            };
            messages.push(
                machine_message::Artifact {
                    package_id: unit.pkg.package_id().to_spec(),
                    manifest_path: PathBuf::from(unit.pkg.manifest_path()),
                    target: &unit.target,
                    profile: machine_message::ArtifactProfile {
                        opt_level: profile.opt_level.as_str(),
                        debuginfo: Some(debuginfo),
                        debug_assertions: profile.debug_assertions,
                        overflow_checks: profile.overflow_checks,
                        test: unit.mode.is_any_test(),
                    },
                    features: unit.features.iter().map(|s| s.to_string()).collect(),
                    filenames,
                    executable,
                    fresh: false,
                }
                .to_json_string(),
            );
        }
    }
    messages.push(machine_message::BuildFinished { success }.to_json_string());
    let mut shell = build_runner.bcx.gctx.shell();
    for message in messages {
        writeln!(shell.out(), "{message}")?;
    }
    Ok(())
}

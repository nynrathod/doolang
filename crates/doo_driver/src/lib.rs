//! # Doo Driver
//!
//! Compiler driver - Phase 10: Clean compilation orchestration.
//! Single source of truth for all compilation commands.

pub mod cli;
pub mod commands;
pub mod compile;
pub mod incremental;
pub mod loader;
pub mod lockfile;
pub mod macro_expand;
pub mod manifest;
pub mod migrate;
pub mod naming_check;
pub mod resolver;

use std::env;
use std::fs;
use std::io::IsTerminal;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

pub use cli::{Cli, Commands};
pub use commands::{build, check, clean, explain, run};
pub use compile::{compile_project, discover_main_doo_candidates, CompileOptions, CompileResult};
pub use doo_codegen::OptLevel;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const ERROR: &str = "✗ ";
const CHECK: &str = "✓ ";

// Type aliases for backward compatibility with callback-based API
pub type CompileFn = fn(CompileOptions) -> Result<CompileResult, String>;
pub type DiscoverFn = fn(&Path, usize, usize) -> Vec<PathBuf>;

pub fn initialize() {
    #[cfg(target_os = "windows")]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn SetConsoleOutputCP(code_page: u32) -> i32;
        }
        unsafe {
            SetConsoleOutputCP(65001);
        }
    }
}

pub fn run_command_with_compiler(
    mut path: PathBuf,
    keep_ll: bool,
    debug: bool,
    args: Vec<String>,
    compile_fn: CompileFn,
    discover_fn: DiscoverFn,
) -> i32 {
    // Multiple project detection
    if env::var("DOO_ENTRY").is_err() && !path.is_file() {
        let candidates = discover_fn(&path, 4, 25);
        if candidates.len() == 1 {
            path = candidates[0].clone();
        } else if candidates.len() > 1 {
            // Non-interactive: pick deterministic default
            // (shallowest path, alphabetical tiebreaker)
            let search_root = path.clone();
            let mut best: Option<(usize, String, PathBuf)> = None;
            for c in &candidates {
                let rel_depth = c
                    .strip_prefix(&search_root)
                    .ok()
                    .map(|p: &Path| p.components().count())
                    .unwrap_or_else(|| c.components().count());
                let key_str = c.display().to_string();
                match &best {
                    None => best = Some((rel_depth, key_str, c.clone())),
                    Some((best_depth, best_str, _)) => {
                        if rel_depth < *best_depth
                            || (rel_depth == *best_depth && key_str < *best_str)
                        {
                            best = Some((rel_depth, key_str, c.clone()));
                        }
                    }
                }
            }

            if let Some((_, _, chosen)) = best {
                path = chosen;
            }
        }
    }

    let debug_enabled = debug || cfg!(debug_assertions);

    // Determine working directory for .env loading.
    // Walk up from the entry file to find the nearest .env.
    // Falls back to the entry file's directory.
    let run_root: PathBuf = {
        let start = if path.is_file() {
            let p = path.parent().unwrap_or_else(|| Path::new("."));
            if p.as_os_str().is_empty() {
                Path::new(".")
            } else {
                p
            }
        } else {
            &path
        };
        let mut current = start.to_path_buf();
        loop {
            if current.join(".env").exists() {
                break;
            }
            match current.parent() {
                Some(parent) if parent != current => current = parent.to_path_buf(),
                _ => {
                    current = start.to_path_buf();
                    break;
                }
            }
        }
        current
    };

    // Canonicalize to absolute path so spawned processes resolve correctly.
    // Relative paths (e.g., "." or "tests/...") cause Windows os error 123.
    let run_root = run_root.canonicalize().unwrap_or(run_root);

    let temp_name = format!("temp_doo_{}", std::process::id());

    // Find compiler build directory: DOO_BUILD_ROOT > Cargo.toml walk-up > ~/.doo
    let doo_compiler_root = if let Ok(build_root) = env::var("DOO_BUILD_ROOT") {
        PathBuf::from(build_root)
    } else if let Ok(exe_path) = env::current_exe() {
        let mut search_path = exe_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();

        let mut found_cargo_root = None;
        loop {
            if search_path.join("Cargo.toml").exists() {
                found_cargo_root = Some(search_path.clone());
                break;
            }

            match search_path.parent() {
                Some(parent) if parent != search_path => {
                    search_path = parent.to_path_buf();
                }
                _ => break,
            }
        }

        if let Some(root) = found_cargo_root {
            root
        } else {
            let home_dir = env::var("HOME")
                .or_else(|_| env::var("USERPROFILE"))
                .unwrap_or_else(|_| String::from("."));
            PathBuf::from(home_dir).join(".doo")
        }
    } else {
        let home_dir = env::var("HOME")
            .or_else(|_| env::var("USERPROFILE"))
            .unwrap_or_else(|_| String::from("."));
        PathBuf::from(home_dir).join(".doo")
    };

    // Platform-specific target directory
    let target_root = if cfg!(windows) {
        "target-windows"
    } else if cfg!(target_os = "macos") {
        "target"
    } else {
        "target-linux"
    };

    let base_is_already_target_root = doo_compiler_root
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n == target_root)
        .unwrap_or(false);

    let target_dir = if base_is_already_target_root {
        doo_compiler_root.join("release")
    } else {
        doo_compiler_root.join(target_root).join("release")
    };

    if !target_dir.exists() {
        let _ = fs::create_dir_all(&target_dir);
    }

    let output_path_buf = target_dir.join(&temp_name);
    let output_name = output_path_buf.to_string_lossy().to_string();

    let exe_name = if cfg!(windows) {
        format!("{}.exe", temp_name)
    } else {
        temp_name.clone()
    };
    let exe_full_path = target_dir.join(&exe_name);

    // ========================================================================
    // Incremental Compilation — skip rebuild when source files haven't changed
    // ========================================================================
    let cache_dir = run_root.join(".doo-cache");
    // Per-file cached executable: use the input file's stem so different
    // entry points in the same directory each get their own cached binary.
    let input_stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    // The cached exe name carries the COMPILER BUILD hash: the cache
    // manifest holds one global compiler hash, but the exe is
    // per-program — without this, one program's recompile refreshes
    // the manifest hash and every OTHER program's stale binary
    // (built by the previous compiler) would look fresh. Tying the
    // exe name to the build makes a compiler change miss the cache
    // for every program in the directory.
    let compiler_build = incremental::CompilationCache::current_compiler_hash();
    let cached_exe_name = if cfg!(windows) {
        format!("cached_{}_{:016x}.exe", input_stem, compiler_build)
    } else {
        format!("cached_{}_{:016x}", input_stem, compiler_build)
    };
    let cached_exe_path = cache_dir.join(&cached_exe_name);
    // Sweep stale exes from previous compiler builds (different hash
    // suffix) so the cache directory doesn't grow one binary per
    // rebuild.
    if let Ok(entries) = fs::read_dir(&cache_dir) {
        let stale_prefix = if cfg!(windows) {
            format!("cached_{}_", input_stem)
        } else {
            format!("cached_{}_", input_stem)
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with(&stale_prefix) && name != cached_exe_name {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    // Discover all .doo files in the project directory
    let doo_files = discover_doo_sources(&run_root);

    let mut cache = incremental::CompilationCache::load(&cache_dir).unwrap_or_else(|_| {
        let mut c = incremental::CompilationCache::new_empty(&cache_dir);
        c.invalidate();
        c
    });

    // Hash all source files and check for changes. The std library
    // sources are inputs too — a std change must invalidate a cached
    // binary exactly like a project change (the cache is only a
    // "nothing the program depends on moved" shortcut).
    for f in &doo_files {
        let _ = cache.needs_rebuild(f);
    }
    for f in discover_doo_sources(&stdlib_root(&run_root)) {
        let _ = cache.needs_rebuild(&f);
    }
    // Inputs the previous build saw but this one does not (deleted or
    // renamed sources — including a switched stdlib root): the cached
    // executable still contains the removed file's code, so its
    // removal is a change exactly like an edit.
    cache.note_removed_inputs();

    let mut used_cache = false;

    // If nothing changed and a cached executable exists, skip compilation.
    // FFI static libraries are statically linked into every program;
    // their identity (mtime-nanos + size) is recorded in the manifest,
    // so a rebuilt FFI lib invalidates the cache deterministically
    // (the old mtime scan missed same-second rebuilds).
    record_ffi_libs(&mut cache, &doo_compiler_root);
    // The std library sources are compiled INTO every program: their
    // identity (mtime-nanos + size) must invalidate the cache too —
    // a std edit otherwise kept serving the stale cached executable
    // (observed: keyAt fix invisible until the manual rebuild).
    record_std_sources(&mut cache, &stdlib_root(&run_root));
    // The compiler itself is an input: a rebuilt compiler must
    // invalidate cached executables exactly like a source change,
    // otherwise a codegen fix stays invisible behind a stale cache.
    if let Ok(exe) = std::env::current_exe() {
        cache.note_ffi_lib(&exe); // same identity scheme (nanos, size)
    }

    if !cache.has_changes() && cached_exe_path.exists() && !doo_files.is_empty()
    {
        let t = std::time::Instant::now();
        if let Ok(()) = fs::copy(&cached_exe_path, &exe_full_path).map(|_| ()) {
            let elapsed = t.elapsed().as_millis();
            eprintln!(
                "\x1b[90m{} No changes, cached build ({}ms)\x1b[0m",
                CHECK, elapsed
            );
            used_cache = true;
        }
        // If copy fails, fall through to full recompile
    }

    if !used_cache {
        let opts = CompileOptions {
            input_path: path.clone(),
            output_name: output_name.clone(),
            dev_mode: false,
            print_ast: false,
            print_hir: false,
            print_mir: false,
            keep_ll,
            keep_obj: false,
            check_only: false,
            show_warnings: std::env::var(doo_core::constants::env_vars::DOO_SHOW_WARNINGS).is_ok(),
            timings: false,
            opt_level: doo_codegen::OptLevel::O3,
        };

        let compile_start = std::time::Instant::now();

        // Smooth spinner — cycles braille frames without flicker.
        // TTY only: redirected stderr must stay clean for pipes and logs.
        let spinner_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let spinner_done_clone = spinner_done.clone();
        let is_tty = std::io::stderr().is_terminal();
        let spinner_handle = std::thread::spawn(move || {
            if !is_tty {
                return;
            }
            let frames = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
            let mut i = 0;
            // Hide cursor to prevent blink
            eprint!("\x1b[?25l");
            let _ = std::io::stderr().flush();
            loop {
                if spinner_done_clone.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                eprint!("\r\x1b[90m{} Compiling...\x1b[0m", frames[i % frames.len()]);
                let _ = std::io::stderr().flush();
                i += 1;
                std::thread::sleep(std::time::Duration::from_millis(80));
            }
            // Restore cursor
            eprint!("\x1b[?25h");
            let _ = std::io::stderr().flush();
        });

        match compile_fn(opts) {
            Ok(result) => {
                spinner_done.store(true, std::sync::atomic::Ordering::Relaxed);
                let _ = spinner_handle.join();
                if result.error_count > 0 || !result.success {
                    eprintln!(
                        "\r\x1b[2K{} Compilation failed with {} errors",
                        ERROR, result.error_count
                    );
                    cleanup_temp(&output_name);
                    return 1;
                }
                let compile_ms = compile_start.elapsed().as_millis();
                eprintln!(
                    "\r\x1b[2K\x1b[90m{} Compiled in {}ms\x1b[0m",
                    CHECK, compile_ms
                );
                let _ = std::io::stdout().flush();

                // Cache the compiled executable for incremental reuse
                let _ = fs::copy(&exe_full_path, &cached_exe_path);
                let _ = cache.save();
            }
            Err(e) => {
                spinner_done.store(true, std::sync::atomic::Ordering::Relaxed);
                let _ = spinner_handle.join();
                eprintln!("\r\x1b[2K{} Failed to compile: {}", ERROR, e);
                cleanup_temp(&output_name);
                return 1;
            }
        }
    }

    // Build command with full environment setup
    let mut cmd = Command::new(&exe_full_path);
    cmd.args(&args)
        .current_dir(&run_root)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    // Windows DLL path management
    #[cfg(windows)]
    {
        let mut dll_dirs: Vec<PathBuf> = Vec::new();

        dll_dirs.push(doo_compiler_root.join("target-windows").join("release"));
        dll_dirs.push(
            doo_compiler_root
                .join("target-windows")
                .join("release")
                .join("deps"),
        );

        let ffi_root = doo_compiler_root.join("ffi_libs");
        if let Ok(entries) = fs::read_dir(&ffi_root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let rel = path.join("target").join("release");
                    if rel.exists() {
                        dll_dirs.push(rel);
                    }
                }
            }
        }

        dll_dirs.retain(|p| p.exists());

        let path_sep = ';';
        let mut new_path = String::new();
        for d in dll_dirs {
            if let Some(s) = d.to_str() {
                new_path.push_str(s);
                new_path.push(path_sep);
            }
        }
        if let Ok(existing) = env::var("PATH") {
            new_path.push_str(&existing);
        }
        if !new_path.is_empty() {
            cmd.env("PATH", new_path);
        }
    }

    // Linux/macOS shared library path management
    // Same as Windows DLL path above — allows dlopen() from within loaded libraries
    #[cfg(not(windows))]
    {
        let mut lib_dirs: Vec<PathBuf> = Vec::new();

        #[cfg(target_os = "linux")]
        {
            lib_dirs.push(doo_compiler_root.join("target-linux").join("release"));
            lib_dirs.push(doo_compiler_root.join("target").join("release"));
        }
        #[cfg(target_os = "macos")]
        {
            lib_dirs.push(doo_compiler_root.join("target").join("release"));
        }

        // Also check ffi_libs subdirectories
        let ffi_root = doo_compiler_root.join("ffi_libs");
        if let Ok(entries) = fs::read_dir(&ffi_root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let rel = path.join("target").join("release");
                    if rel.exists() {
                        lib_dirs.push(rel);
                    }
                }
            }
        }

        lib_dirs.retain(|p| p.exists());

        if !lib_dirs.is_empty() {
            let mut new_ld_path = String::new();
            for d in &lib_dirs {
                if let Some(s) = d.to_str() {
                    new_ld_path.push_str(s);
                    new_ld_path.push(':');
                }
            }

            #[cfg(target_os = "linux")]
            let env_key = "LD_LIBRARY_PATH";
            #[cfg(target_os = "macos")]
            let env_key = "DYLD_LIBRARY_PATH";

            if let Ok(existing) = env::var(env_key) {
                new_ld_path.push_str(&existing);
            }
            cmd.env(env_key, new_ld_path);
        }
    }

    // Load .env file
    let env_file = run_root.join(".env");
    let env_vars = read_env_vars_from_file(&env_file);
    for (key, value) in env_vars {
        if env::var(&key).is_err() {
            cmd.env(key, value);
        }
    }

    if debug_enabled {
        cmd.env("DOO_DEBUG", "1");
    }

    // Forward verbose flag to child process (FFI reads DOO_VERBOSE)
    if env::var(doo_core::constants::env_vars::DOO_VERBOSE).is_ok() {
        cmd.env(doo_core::constants::env_vars::DOO_VERBOSE, "1");
    }

    let code = match cmd.spawn() {
        Ok(mut child) => {
            // Blocking wait: the kernel queues a child that exits before
            // the wait, and Ctrl+C reaches the whole foreground process
            // group — no poll loop or signal handler needed.
            let result = match child.wait() {
                Ok(status) => status.code().unwrap_or(1),
                Err(_) => 1,
            };
            let _ = fs::remove_file(&exe_full_path);
            result
        }
        Err(e) => {
            eprintln!("{} Failed to start process: {}", ERROR, e);
            let _ = fs::remove_file(&exe_full_path);
            1
        }
    };

    let _ = fs::remove_file(&exe_full_path);
    code
}

/// Check a Doo project for errors without compiling.
pub fn check_command(path: PathBuf) -> i32 {
    let opts = CompileOptions {
        input_path: path,
        output_name: "output".to_string(),
        dev_mode: false,
        print_ast: false,
        print_hir: false,
        print_mir: false,
        keep_ll: false,
        keep_obj: false,
        check_only: true,
        show_warnings: std::env::var(doo_core::constants::env_vars::DOO_SHOW_WARNINGS).is_ok(),
        timings: false,
        opt_level: doo_codegen::OptLevel::O3,
    };

    match compile_project(opts) {
        Ok(result) => {
            if result.error_count > 0 || !result.success {
                eprintln!("{} Check failed with {} errors", ERROR, result.error_count);
                1
            } else {
                println!("{} No errors found", CHECK);
                0
            }
        }
        Err(e) => {
            eprintln!("{} Check failed: {}", ERROR, e);
            1
        }
    }
}

/// Clean all build caches and temporary files under the given path.
/// Recursively finds and removes `.doo-cache` directories and temp executables.
pub fn clean_command(path: PathBuf) -> i32 {
    let root = if path.is_file() {
        path.parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    } else {
        path
    };

    if !root.exists() {
        eprintln!(
            "\x1b[1;31m{} Directory does not exist: {}\x1b[0m",
            ERROR,
            root.display()
        );
        return 1;
    }

    eprintln!("\x1b[1m  Cleaning\x1b[0m {}", root.display());

    let mut removed_count = 0u64;
    let mut freed_bytes = 0u64;
    let mut temp_removed = 0u64;

    // Recursively find and remove .doo-cache directories
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(root.clone());

    while let Some(dir) = queue.pop_front() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if name == ".doo-cache" {
                    freed_bytes += dir_size(&p);
                    if fs::remove_dir_all(&p).is_ok() {
                        removed_count += 1;
                    }
                } else if !name.starts_with('.')
                    && name != "target"
                    && name != "target-windows"
                    && name != "target-linux"
                    && name != "node_modules"
                {
                    queue.push_back(p);
                }
            } else {
                // Clean temp executables (temp_doo_*)
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if name.starts_with("temp_doo_") {
                    if let Ok(meta) = p.metadata() {
                        freed_bytes += meta.len();
                    }
                    if fs::remove_file(&p).is_ok() {
                        temp_removed += 1;
                    }
                }
            }
        }
    }

    // Also clean temp files in target directories
    for target_name in &["target-windows", "target", "target-linux"] {
        let target_release = root.join(target_name).join("release");
        if target_release.exists() {
            if let Ok(entries) = fs::read_dir(&target_release) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    if name.starts_with("temp_doo_") {
                        if let Ok(meta) = p.metadata() {
                            freed_bytes += meta.len();
                        }
                        if fs::remove_file(&p).is_ok() {
                            temp_removed += 1;
                        }
                    }
                }
            }
        }
    }

    let total = removed_count + temp_removed;
    if total == 0 {
        eprintln!("  \x1b[90mNothing to clean\x1b[0m");
    } else {
        let (size_str, unit) = format_bytes(freed_bytes);
        let mut parts = Vec::new();
        if removed_count > 0 {
            parts.push(format!(
                "{} cache{}",
                removed_count,
                if removed_count == 1 { "" } else { "s" }
            ));
        }
        if temp_removed > 0 {
            parts.push(format!(
                "{} temp file{}",
                temp_removed,
                if temp_removed == 1 { "" } else { "s" }
            ));
        }
        eprintln!(
            "\x1b[1;32m  Removed\x1b[0m {} ({:.1} {})",
            parts.join(", "),
            size_str,
            unit,
        );
    }
    0
}

/// Format bytes into a human-readable (value, unit) pair.
fn format_bytes(bytes: u64) -> (f64, &'static str) {
    if bytes >= 1_073_741_824 {
        (bytes as f64 / 1_073_741_824.0, "GiB")
    } else if bytes >= 1_048_576 {
        (bytes as f64 / 1_048_576.0, "MiB")
    } else if bytes >= 1024 {
        (bytes as f64 / 1024.0, "KiB")
    } else {
        (bytes as f64, "B")
    }
}

/// Recursively compute total size of a directory.
fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                total += dir_size(&p);
            } else if let Ok(meta) = p.metadata() {
                total += meta.len();
            }
        }
    }
    total
}

pub fn explain_error(code: &str) {
    use doo_core::errors::codes::ErrorCode;

    if let Some(ec) = ErrorCode::from_code(code) {
        let mut emitter = doo_diagnostics::DiagnosticEmitter::new(true);
        let _ = emitter.explain_code(ec);
    } else {
        eprintln!("error: unknown error code `{}`", code);
        eprintln!("  Use `doo --explain E0100` with a valid code");
    }
}

fn read_env_vars_from_file(env_path: &Path) -> Vec<(String, String)> {
    let mut vars = Vec::new();

    if let Ok(content) = fs::read_to_string(env_path) {
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((key, value)) = line.split_once('=') {
                let key = key.trim().trim_start_matches("export ").trim().to_string();
                let value = strip_surrounding_quotes(value);
                if !key.is_empty() {
                    vars.push((key, value));
                }
            }
        }
    }

    vars
}

fn strip_surrounding_quotes(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 {
        let first = value.as_bytes()[0];
        let last = value.as_bytes()[value.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return value[1..value.len() - 1].to_string();
        }
    }
    value.to_string()
}

fn cleanup_temp(output_name: &str) {
    let _ = fs::remove_file(output_name);
    if cfg!(windows) {
        let _ = fs::remove_file(format!("{}.exe", output_name));
    }
}

/// Recursively discover all .doo source files in a project directory.
/// Resolve the std library directory for cache hashing: the
/// explicit `DOO_STDLIB_PATH` override, else walk up from the project
/// root for `library/std` (the repository layout). Toolchain-layout
/// resolution (next to the compiler binary) is handled by the module
/// loader at compile time — a std that the loader finds but this
/// walk misses can only happen with a relocated binary, and the
/// compiler-hash check still catches binary/std mismatches.
/// Record the identity (mtime nanos + size) of every FFI static
/// library the build links, so a rebuilt lib invalidates cached
/// executables deterministically.
fn record_ffi_libs(cache: &mut incremental::CompilationCache, compiler_root: &Path) {
    let release = compiler_root.join("release");
    let Ok(entries) = fs::read_dir(&release) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let is_lib = p
            .extension()
            .map(|e| e == "a" || e == "lib")
            .unwrap_or(false);
        if is_lib {
            cache.note_ffi_lib(&p);
        }
    }
}

/// Record the identity of every std-library source file (they are
/// inlined into each compilation, not separately linked).
fn record_std_sources(cache: &mut incremental::CompilationCache, std_root: &Path) {
    let Ok(entries) = fs::read_dir(std_root) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().map(|e| e == "doo").unwrap_or(false) {
            cache.note_ffi_lib(&p); // same identity scheme (nanos, size)
        }
    }
}

fn stdlib_root(project_root: &Path) -> PathBuf {
    if let Ok(p) = env::var("DOO_STDLIB_PATH") {
        let p = PathBuf::from(p);
        if p.join("array.doo").exists() {
            return p;
        }
    }
    let mut current = project_root.to_path_buf();
    for _ in 0..10 {
        let lib_std = current.join("library").join("std");
        if lib_std.join("array.doo").exists() {
            return lib_std;
        }
        if !current.pop() {
            break;
        }
    }
    PathBuf::new()
}

fn discover_doo_sources(root: &Path) -> Vec<PathBuf> {
    let mut results = Vec::new();
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(root.to_path_buf());

    while let Some(dir) = queue.pop_front() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                // Skip hidden dirs, target dirs, cache dirs, node_modules
                if name.starts_with('.')
                    || name == "target"
                    || name == "target-windows"
                    || name == "target-linux"
                    || name == "node_modules"
                {
                    continue;
                }
                // Skip subdirectories that are separate project roots (contain
                // their own main.doo).  This prevents dynamically generated
                // project files from invalidating the parent project's cache.
                if dir.as_path() != root && path.join("main.doo").exists() {
                    continue;
                }
                queue.push_back(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("doo") {
                results.push(path);
            }
        }
    }
    results.sort();
    results
}

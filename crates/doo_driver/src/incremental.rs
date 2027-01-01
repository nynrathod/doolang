//! Incremental Compilation — file hashing, cache manifest, selective rebuild.
//!
//! ## Architecture
//!
//! The incremental compilation system works by:
//! 1. Hashing each source file's contents
//! 2. Comparing hashes against a cached manifest
//! 3. Only recompiling files whose hashes have changed
//! 4. Re-linking only when any object file has changed
//!
//! ## Cache Layout
//!
//! ```text
//! .doo-cache/
//!   manifest.json       # { file -> hash } mapping
//!   obj/                # Cached object files
//!     main.doo.o
//!     models.doo.o
//! ```
//!
//! ## Usage
//!
//! ```ignore
//! let mut cache = CompilationCache::load(".doo-cache")?;
//!
//! for file in source_files {
//!     if cache.needs_rebuild(&file) {
//!         compile(file);
//!         cache.update(&file, new_hash);
//!     }
//! }
//!
//! if cache.has_changes() {
//!     link_all();
//! }
//!
//! cache.save()?;
//! ```

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

/// Size of the read buffer for file hashing.
const HASH_BUF_SIZE: usize = 8192;

/// Cache manifest for incremental compilation.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CacheManifest {
    /// Version of the cache format (for invalidation on changes).
    pub version: u32,
    /// Source file path → content hash.
    pub file_hashes: HashMap<String, u64>,
    /// Compiler version hash (invalidate on compiler changes).
    pub compiler_hash: u64,
    /// FFI static libraries (path → mtime_nanos + size). The libs are
    /// statically linked into every built program; mtime comparison
    /// alone missed same-second rebuilds (observed: a freshly rebuilt
    /// libdoo_ffi_core.a lost the race against the cached exe's mtime
    /// and stale FFI code kept running).
    pub ffi_libs: HashMap<String, (u128, u64)>,
}

impl Default for CacheManifest {
    fn default() -> Self {
        Self {
            version: 1,
            file_hashes: HashMap::new(),
            compiler_hash: 0,
            ffi_libs: HashMap::new(),
        }
    }
}

/// Manages the incremental compilation cache.
pub struct CompilationCache {
    /// Path to the cache directory.
    cache_dir: PathBuf,
    /// Previous build's manifest (loaded from disk).
    previous: CacheManifest,
    /// Current build's manifest (built during compilation).
    current: CacheManifest,
    /// Files that need rebuilding.
    dirty_files: Vec<String>,
    /// Whether any file has changed since last build.
    has_changes: bool,
}

impl CompilationCache {
    /// Load or create a compilation cache at the given directory.
    pub fn load(cache_dir: &Path) -> io::Result<Self> {
        let manifest_path = cache_dir.join("manifest.json");

        let previous = if manifest_path.exists() {
            let contents = std::fs::read_to_string(&manifest_path)?;
            serde_json::from_str(&contents).unwrap_or_default()
        } else {
            CacheManifest::default()
        };

        let compiler_hash = Self::current_compiler_hash();

        let mut cache = Self {
            cache_dir: cache_dir.to_path_buf(),
            previous,
            current: CacheManifest::default(),
            dirty_files: Vec::new(),
            has_changes: false,
        };

        // Invalidate cache if compiler binary changed
        if cache.previous.compiler_hash != compiler_hash {
            cache.invalidate();
        }
        cache.current.compiler_hash = compiler_hash;

        Ok(cache)
    }

    /// Create an empty cache (no previous manifest).
    pub fn new_empty(cache_dir: &Path) -> Self {
        let mut current = CacheManifest::default();
        current.compiler_hash = Self::current_compiler_hash();
        Self {
            cache_dir: cache_dir.to_path_buf(),
            previous: CacheManifest::default(),
            current,
            dirty_files: Vec::new(),
            has_changes: false,
        }
    }

    /// Hash the current compiler binary.
    ///
    /// The FULL binary content is hashed. A header-only sample missed
    /// small code changes landing past the first pages (observed: a
    /// monomorphizer fix produced a byte-identical first 8KB and the
    /// same size, so stale artifacts kept running). Reading a few MB
    /// once per compile is negligible next to codegen.
    pub fn current_compiler_hash() -> u64 {
        use std::io::Read;
        if let Ok(exe) = std::env::current_exe() {
            if let Ok(mut f) = std::fs::File::open(&exe) {
                let mut data = Vec::new();
                if f.read_to_end(&mut data).is_ok() {
                    return Self::hash_bytes(&data);
                }
            }
        }
        0
    }

    /// Check if a source file needs recompilation.
    ///
    /// Computes the file's content hash and compares with the cached hash.
    /// Returns `true` if the file is new or has changed. A file that
    /// cannot be READ is treated as changed — a transient read failure
    /// must never let the cache serve a stale binary (the call site
    /// used to discard the error, and an unread input was silently
    /// treated as unchanged).
    pub fn needs_rebuild(&mut self, file_path: &Path) -> io::Result<bool> {
        let path_str = file_path.to_string_lossy().to_string();
        let content = match std::fs::read(file_path) {
            Ok(c) => c,
            Err(e) => {
                // Unreadable input: force the rebuild path so a stale
                // cached executable cannot be served for it.
                self.dirty_files.push(path_str);
                self.has_changes = true;
                return Err(e);
            }
        };
        let hash = Self::hash_bytes(&content);

        self.current.file_hashes.insert(path_str.clone(), hash);

        let needs_rebuild = match self.previous.file_hashes.get(&path_str) {
            Some(prev_hash) => *prev_hash != hash,
            None => true, // New file
        };

        if needs_rebuild {
            self.dirty_files.push(path_str);
            self.has_changes = true;
        }

        Ok(needs_rebuild)
    }

    /// Mark inputs that were present in the previous build but are
    /// absent now. Call AFTER the discovery loop has recorded every
    /// input of THIS build. A source file that was DELETED (or renamed)
    /// must invalidate the cache exactly like an edit: the cached
    /// executable still contains the removed file's code, so serving
    /// it after the deletion is stale. Before this check a vanished
    /// file simply dropped out of the manifest and a project with no
    /// other edits kept running the old binary.
    pub fn note_removed_inputs(&mut self) {
        let removed: Vec<String> = self
            .previous
            .file_hashes
            .keys()
            .filter(|k| !self.current.file_hashes.contains_key(*k))
            .cloned()
            .collect();
        if !removed.is_empty() {
            self.has_changes = true;
            self.dirty_files.extend(removed);
        }
    }

    /// Check if any files have changed since the last build.
    pub fn has_changes(&self) -> bool {
        self.has_changes
    }

    /// Record an FFI static library (path, mtime nanos, size) and
    /// report whether it changed versus the previous manifest.
    pub fn note_ffi_lib(&mut self, path: &Path) {
        let Ok(meta) = std::fs::metadata(path) else {
            return;
        };
        let Ok(mtime) = meta.modified() else {
            return;
        };
        let nanos = mtime
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let size = meta.len();
        let key = path.to_string_lossy().to_string();
        if self.previous.ffi_libs.get(&key) != Some(&(nanos, size)) {
            self.has_changes = true;
        }
        self.current.ffi_libs.insert(key, (nanos, size));
    }

    /// Get the list of files that need rebuilding.
    pub fn dirty_files(&self) -> &[String] {
        &self.dirty_files
    }

    /// Save the current manifest to disk.
    pub fn save(&self) -> io::Result<()> {
        // Create cache directory if needed
        std::fs::create_dir_all(&self.cache_dir)?;
        std::fs::create_dir_all(self.cache_dir.join("obj"))?;

        let manifest_path = self.cache_dir.join("manifest.json");
        let json = serde_json::to_string_pretty(&self.current)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
        std::fs::write(manifest_path, json)?;

        Ok(())
    }

    /// Get the path where a cached object file should be stored.
    pub fn object_path(&self, source_file: &Path) -> PathBuf {
        let stem = source_file
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        self.cache_dir.join("obj").join(format!("{}.o", stem))
    }

    /// Invalidate the entire cache (force full rebuild).
    pub fn invalidate(&mut self) {
        self.previous = CacheManifest::default();
        self.has_changes = true;
    }

    /// Simple FNV-1a hash for file contents.
    /// Fast, deterministic, good enough for cache invalidation.
    fn hash_bytes(data: &[u8]) -> u64 {
        let mut hash: u64 = 0xcbf29ce484222325; // FNV offset basis
        for &byte in data {
            hash ^= byte as u64;
            hash = hash.wrapping_mul(0x100000001b3); // FNV prime
        }
        hash
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hash_deterministic() {
        let data = b"hello world";
        assert_eq!(
            CompilationCache::hash_bytes(data),
            CompilationCache::hash_bytes(data)
        );
    }

    #[test]
    fn test_hash_different() {
        assert_ne!(
            CompilationCache::hash_bytes(b"hello"),
            CompilationCache::hash_bytes(b"world")
        );
    }

    #[test]
    fn test_default_manifest() {
        let manifest = CacheManifest::default();
        assert_eq!(manifest.version, 1);
        assert!(manifest.file_hashes.is_empty());
    }

    #[test]
    fn test_deleted_input_invalidates() {
        // A file recorded by the previous build that is absent from
        // the current discovery must mark the cache dirty: the cached
        // executable still contains the deleted file's code.
        let dir = std::env::temp_dir().join("doo_inc_test_deleted");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.doo");
        std::fs::write(&a, b"fn a() {}").unwrap();

        let mut cache = CompilationCache::load(&dir).unwrap();
        assert!(cache.needs_rebuild(&a).unwrap()); // new file
        cache.save().unwrap();
        drop(cache);

        // Second build: same inputs → nothing changed.
        let mut cache = CompilationCache::load(&dir).unwrap();
        cache.needs_rebuild(&a).unwrap();
        assert!(!cache.has_changes());
        drop(cache);

        // Delete the file: the next load must see the removal as a
        // change even though no surviving file changed.
        std::fs::remove_file(&a).unwrap();
        let mut cache = CompilationCache::load(&dir).unwrap();
        // (discovery finds nothing now; nothing calls needs_rebuild)
        cache.note_removed_inputs();
        assert!(cache.has_changes());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_unreadable_input_forces_rebuild() {
        let dir = std::env::temp_dir().join("doo_inc_test_unreadable");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.doo");
        std::fs::write(&a, b"fn a() {}").unwrap();
        let mut cache = CompilationCache::load(&dir).unwrap();
        cache.needs_rebuild(&a).unwrap();
        cache.save().unwrap();
        drop(cache);

        // Make the input unreadable (permissions) — needs_rebuild
        // must report changed (Err), never silently unchanged.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o000)).unwrap();
        let mut cache = CompilationCache::load(&dir).unwrap();
        assert!(cache.needs_rebuild(&a).is_err());
        assert!(cache.has_changes());
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o644)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

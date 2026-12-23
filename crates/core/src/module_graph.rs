// Serializable module graph for persistent storage and incremental rebuilds.
//
// The persistent module graph is serialized to disk between builds,
// enabling incremental rebuilds by comparing content hashes of the
// current build against the previous one. Only changed modules and
// their dependents are re-transformed.

use crate::module::{ModuleId, ModuleKind};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tracing::{debug, info};

/// Serializable representation of a single module in the graph
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModuleNode {
    pub id: ModuleId,
    pub path: PathBuf,
    pub kind: String,
    pub content_hash: u64,
    /// Direct dependency module IDs
    pub dependencies: Vec<ModuleId>,
    /// Dynamic import module IDs
    pub dynamic_dependencies: Vec<ModuleId>,
}

/// Serializable representation of the entire module graph
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SerializableModuleGraph {
    /// All modules keyed by ModuleId
    pub modules: HashMap<ModuleId, ModuleNode>,
    /// Entry point module IDs
    pub entry_modules: Vec<ModuleId>,
    /// Reverse dependency map: module ID → modules that depend on it
    pub reverse_deps: HashMap<ModuleId, Vec<ModuleId>>,
    /// Build timestamp
    pub built_at: u64,
    /// Git tree hash at build time (for fast cache invalidation)
    #[serde(default)]
    pub git_tree_hash: Option<String>,
}

impl SerializableModuleGraph {
    pub fn new() -> Self {
        Self {
            modules: HashMap::new(),
            entry_modules: Vec::new(),
            reverse_deps: HashMap::new(),
            built_at: 0,
            git_tree_hash: None,
        }
    }

    /// Add a module to the graph
    pub fn add_module(&mut self, id: ModuleId, path: PathBuf, kind: ModuleKind, content_hash: u64) {
        let kind_str = match kind {
            ModuleKind::Tsx => "tsx",
            ModuleKind::TypeScript => "ts",
            ModuleKind::Jsx => "jsx",
            ModuleKind::JavaScript => "js",
            ModuleKind::Css => "css",
            ModuleKind::Json => "json",
            ModuleKind::Wasm => "wasm",
            ModuleKind::Vue => "vue",
            ModuleKind::Svelte => "svelte",
            ModuleKind::Astro => "astro",
            ModuleKind::Worker => "worker",
            ModuleKind::SharedWorker => "sharedworker",
            ModuleKind::Asset => "asset",
            ModuleKind::Mdx => "mdx",
            ModuleKind::Graphql => "graphql",
            ModuleKind::Yaml => "yaml",
            ModuleKind::Csv => "csv",
            ModuleKind::Tsv => "tsv",
            ModuleKind::Sass => "sass",
            ModuleKind::Toml => "toml",
            ModuleKind::Shader => "shader",
            ModuleKind::Unknown => "unknown",
        };

        self.modules.insert(
            id,
            ModuleNode {
                id,
                path,
                kind: kind_str.to_string(),
                content_hash,
                dependencies: Vec::new(),
                dynamic_dependencies: Vec::new(),
            },
        );
    }

    /// Add a static dependency edge.
    pub fn add_dependency(&mut self, from: ModuleId, to: ModuleId) {
        if let Some(module) = self.modules.get_mut(&from)
            && !module.dependencies.contains(&to)
        {
            module.dependencies.push(to);
        }
        // Dedup the reverse edge too — the forward edge is deduped above,
        // but add_dependency can be called with the same (from, to) pair
        // multiple times (e.g. re-resolution during incremental rebuilds),
        // which would otherwise leave duplicate entries in reverse_deps.
        let reverse = self.reverse_deps.entry(to).or_default();
        if !reverse.contains(&from) {
            reverse.push(from);
        }
    }

    /// Add a dynamic import edge.
    pub fn add_dynamic_dependency(&mut self, from: ModuleId, to: ModuleId) {
        if let Some(module) = self.modules.get_mut(&from)
            && !module.dynamic_dependencies.contains(&to)
        {
            module.dynamic_dependencies.push(to);
        }
        // Dedup the reverse edge (see add_dependency).
        let reverse = self.reverse_deps.entry(to).or_default();
        if !reverse.contains(&from) {
            reverse.push(from);
        }
    }

    /// The order modules run in when `roots` are loaded one after the other:
    /// what a module imports, in the order written, before the module. Lazy
    /// parts follow.
    pub fn evaluation_order(&self, roots: &[ModuleId]) -> HashMap<ModuleId, usize> {
        let mut order: HashMap<ModuleId, usize> = HashMap::new();
        let mut lazy: Vec<ModuleId> = self
            .modules
            .values()
            .flat_map(|m| m.dynamic_dependencies.iter().copied())
            .collect();
        lazy.sort_unstable();
        let mut seen = std::collections::HashSet::new();
        for root in roots.iter().copied().chain(lazy) {
            if !seen.insert(root) {
                continue;
            }
            let mut stack = vec![(root, 0usize)];
            while let Some((id, next)) = stack.pop() {
                let dep = self.modules.get(&id).and_then(|m| m.dependencies.get(next));
                let Some(&dep) = dep else {
                    order.insert(id, order.len());
                    continue;
                };
                stack.push((id, next + 1));
                if seen.insert(dep) {
                    stack.push((dep, 0));
                }
            }
        }
        order
    }

    /// Files of the project that import each other in a circle, statically:
    /// one circle for each group of files, starting at the first by name.
    pub fn static_cycles(&self) -> Vec<Vec<PathBuf>> {
        let own = |id: &ModuleId| {
            self.modules
                .get(id)
                .filter(|m| !m.path.components().any(|c| c.as_os_str() == "node_modules"))
        };
        // What imports nothing of the rest is in no circle; repeat.
        let mut out_edges: HashMap<ModuleId, usize> = HashMap::new();
        for (id, _) in self.modules.iter().filter(|(id, _)| own(id).is_some()) {
            let deps = &self.modules[id].dependencies;
            let n = deps.iter().filter(|d| *d != id && own(d).is_some()).count();
            out_edges.insert(*id, n);
        }
        let mut leaves: Vec<ModuleId> = out_edges
            .iter()
            .filter(|(_, n)| **n == 0)
            .map(|(id, _)| *id)
            .collect();
        while let Some(leaf) = leaves.pop() {
            out_edges.remove(&leaf);
            for importer in self.reverse_deps.get(&leaf).into_iter().flatten() {
                let statically = |m: &ModuleNode| m.dependencies.contains(&leaf);
                if *importer != leaf
                    && self.modules.get(importer).is_some_and(statically)
                    && let Some(n) = out_edges.get_mut(importer)
                {
                    *n -= 1;
                    if *n == 0 {
                        leaves.push(*importer);
                    }
                }
            }
        }
        let mut rest: Vec<ModuleId> = out_edges.into_keys().collect();
        rest.sort_by(|a, b| self.modules[a].path.cmp(&self.modules[b].path));
        let mut open: HashSet<ModuleId> = rest.iter().copied().collect();
        let mut cycles = Vec::new();
        for start in rest {
            if !open.contains(&start) {
                continue;
            }
            // The shortest way from `start` back to itself.
            let mut came_from: HashMap<ModuleId, ModuleId> = HashMap::new();
            let mut queue = std::collections::VecDeque::from([start]);
            while let Some(at) = queue.pop_front() {
                if came_from.contains_key(&start) {
                    break;
                }
                for dep in &self.modules[&at].dependencies {
                    if *dep != at && open.contains(dep) && !came_from.contains_key(dep) {
                        came_from.insert(*dep, at);
                        queue.push_back(*dep);
                    }
                }
            }
            open.remove(&start);
            let Some(mut at) = came_from.get(&start).copied() else {
                continue;
            };
            let mut cycle = vec![];
            while at != start {
                open.remove(&at);
                cycle.push(self.modules[&at].path.clone());
                at = came_from[&at];
            }
            cycle.push(self.modules[&start].path.clone());
            cycle.reverse();
            cycles.push(cycle);
        }
        cycles
    }

    /// Set entry modules
    pub fn set_entries(&mut self, entries: Vec<ModuleId>) {
        self.entry_modules = entries;
    }

    /// Find all modules that changed by comparing content hashes
    /// with a previous graph snapshot
    pub fn find_changed_modules(&self, previous: &SerializableModuleGraph) -> HashSet<ModuleId> {
        let mut changed: HashSet<ModuleId> = HashSet::new();

        for (id, module) in &self.modules {
            match previous.modules.get(id) {
                Some(prev_module) => {
                    if module.content_hash != prev_module.content_hash {
                        debug!(
                            "Changed module: {:?} (hash {} → {})",
                            module.path, prev_module.content_hash, module.content_hash
                        );
                        changed.insert(*id);
                    }
                }
                None => {
                    debug!("New module: {:?}", module.path);
                    changed.insert(*id);
                }
            }
        }

        // Also mark modules that were removed (their dependents need rebuild)
        for id in previous.modules.keys() {
            if !self.modules.contains_key(id)
                && let Some(rev_deps) = previous.reverse_deps.get(id)
            {
                for dep_id in rev_deps {
                    if self.modules.contains_key(dep_id) {
                        changed.insert(*dep_id);
                    }
                }
            }
        }

        changed
    }

    /// Compute the transitive closure of dependents for a set of changed modules.
    /// Returns all modules that need to be re-transformed.
    pub fn compute_affected(&self, changed: &HashSet<ModuleId>) -> HashSet<ModuleId> {
        let mut affected = changed.clone();
        let mut queue: Vec<ModuleId> = changed.iter().copied().collect();

        while let Some(id) = queue.pop() {
            if let Some(rev_deps) = self.reverse_deps.get(&id) {
                for dep_id in rev_deps {
                    if affected.insert(*dep_id) {
                        queue.push(*dep_id);
                    }
                }
            }
        }

        affected
    }

    /// Get all modules that are NOT in the affected set (can be skipped)
    pub fn compute_unchanged(&self, affected: &HashSet<ModuleId>) -> Vec<ModuleId> {
        self.modules
            .keys()
            .filter(|id| !affected.contains(id))
            .copied()
            .collect()
    }

    /// Serialize to disk using bincode, wrapped in the local-cache MAC
    /// envelope so a tampered `module_graph.bin` can never feed attacker
    /// module metadata into a build.
    pub fn save_to_disk(&self, path: &Path) -> Result<()> {
        self.save_to_disk_bound(path, "")
    }

    /// [`save_to_disk`](Self::save_to_disk) with a freshness binding
    /// (SECURITY-100 #57): the toolchain/config fingerprint is written inside
    /// the MAC'd envelope, and [`load_from_disk_bound`](Self::load_from_disk_bound)
    /// refuses a graph saved under any other binding.
    pub fn save_to_disk_bound(&self, path: &Path, binding: &str) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut data = graph_binding_header(binding);
        data.extend(bincode::serde::encode_to_vec(
            self,
            bincode::config::standard(),
        )?);
        let key =
            pledgepack_cache::local_integrity_key(path.parent().unwrap_or_else(|| Path::new(".")));
        let data = pledgepack_cache::protect_blob(&key, &data);
        pledgepack_cache::atomic_write(path, &data)?;
        info!("Module graph saved: {} modules", self.modules.len());
        Ok(())
    }

    /// Load from disk using bincode with memory-mapped I/O for large graphs
    pub fn load_from_disk(path: &Path) -> Result<Self> {
        Self::load_from_disk_bound(path, "")
    }

    /// Load a graph saved with [`save_to_disk_bound`](Self::save_to_disk_bound)
    /// under the same `binding`; any other binding (another pledgepack
    /// version, another config) is an error.
    pub fn load_from_disk_bound(path: &Path, binding: &str) -> Result<Self> {
        let file = std::fs::File::open(path)?;
        let metadata = file.metadata()?;

        // Use memmap2 for zero-copy reads of large module graphs
        let data: Vec<u8> = if metadata.len() > 4096 {
            let mmap = unsafe { memmap2::Mmap::map(&file)? };
            mmap.as_ref().to_vec()
        } else {
            std::fs::read(path)?
        };

        let key =
            pledgepack_cache::local_integrity_key(path.parent().unwrap_or_else(|| Path::new(".")));
        let payload = pledgepack_cache::verify_blob(&key, &data).ok_or_else(|| {
            anyhow::anyhow!(
                "module graph failed integrity verification (unsigned or tampered): {}",
                path.display()
            )
        })?;

        let header = graph_binding_header(binding);
        let Some(payload) = payload.strip_prefix(header.as_slice()) else {
            anyhow::bail!(
                "module graph {} was saved by another pledgepack version or config — ignoring it",
                path.display()
            );
        };
        let (graph, _) = bincode::serde::decode_from_slice::<SerializableModuleGraph, _>(
            payload,
            bincode::config::standard(),
        )?;
        info!("Module graph loaded: {} modules", graph.modules.len());
        Ok(graph)
    }

    /// Check if a graph snapshot exists on disk
    pub fn exists_on_disk(path: &Path) -> bool {
        path.exists()
    }
}

/// `PLGGRAPH` || BLAKE3(binding): the freshness header inside the MAC'd blob.
fn graph_binding_header(binding: &str) -> Vec<u8> {
    let mut h = b"PLGGRAPH".to_vec();
    h.extend_from_slice(blake3::hash(binding.as_bytes()).as_bytes());
    h
}

impl Default for SerializableModuleGraph {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_changed_modules() {
        let mut prev = SerializableModuleGraph::new();
        prev.add_module(0, PathBuf::from("/src/a.ts"), ModuleKind::TypeScript, 100);
        prev.add_module(1, PathBuf::from("/src/b.ts"), ModuleKind::TypeScript, 200);
        prev.add_dependency(0, 1);

        let mut curr = SerializableModuleGraph::new();
        curr.add_module(0, PathBuf::from("/src/a.ts"), ModuleKind::TypeScript, 100);
        curr.add_module(1, PathBuf::from("/src/b.ts"), ModuleKind::TypeScript, 999);

        let changed = curr.find_changed_modules(&prev);
        assert!(changed.contains(&1));
        assert!(!changed.contains(&0));
    }

    #[test]
    fn circles_are_found_once_and_by_name() {
        let mut g = SerializableModuleGraph::new();
        let names = [
            "main",
            "a",
            "b",
            "c",
            "x",
            "y",
            "node_modules/p",
            "node_modules/q",
        ];
        for (i, n) in names.iter().enumerate() {
            let path = PathBuf::from(format!("/app/{n}.ts"));
            g.add_module(i as ModuleId, path, ModuleKind::TypeScript, 0);
        }
        // main → a → b → c → a (and b → a), x ⇄ y through import(), p ⇄ q.
        for (from, to) in [
            (0, 1),
            (1, 2),
            (2, 3),
            (3, 1),
            (0, 4),
            (4, 5),
            (6, 7),
            (7, 6),
            (0, 6),
        ] {
            g.add_dependency(from, to);
        }
        g.add_dynamic_dependency(5, 4);
        assert_eq!(
            g.static_cycles(),
            [["/app/a.ts", "/app/b.ts", "/app/c.ts"]
                .map(PathBuf::from)
                .to_vec()]
        );
        g.add_dependency(4, 4);
        assert_eq!(
            g.static_cycles().len(),
            1,
            "a file that imports itself is fine"
        );
    }

    #[test]
    fn test_affected_dependents() {
        let mut graph = SerializableModuleGraph::new();
        graph.add_module(0, PathBuf::from("/src/a.ts"), ModuleKind::TypeScript, 100);
        graph.add_module(1, PathBuf::from("/src/b.ts"), ModuleKind::TypeScript, 200);
        graph.add_module(2, PathBuf::from("/src/c.ts"), ModuleKind::TypeScript, 300);
        graph.add_dependency(0, 1);
        graph.add_dependency(1, 2);

        let mut changed = HashSet::new();
        changed.insert(2);

        let affected = graph.compute_affected(&changed);
        assert!(affected.contains(&2));
        assert!(affected.contains(&1));
        assert!(affected.contains(&0));
    }

    #[test]
    fn test_save_load_roundtrip() {
        let dir = std::env::temp_dir().join("pledgepack_graph_test");
        let path = dir.join("module_graph.bin");

        let mut graph = SerializableModuleGraph::new();
        graph.add_module(0, PathBuf::from("/src/a.ts"), ModuleKind::TypeScript, 100);
        graph.add_module(1, PathBuf::from("/src/b.ts"), ModuleKind::TypeScript, 200);
        graph.add_dependency(0, 1);
        graph.set_entries(vec![0]);

        graph.save_to_disk(&path).unwrap();
        let loaded = SerializableModuleGraph::load_from_disk(&path).unwrap();

        assert_eq!(loaded.modules.len(), 2);
        assert_eq!(loaded.entry_modules, vec![0]);
        assert!(loaded.reverse_deps.get(&1).unwrap().contains(&0));
    }

    /// SECURITY-100 #57 / ROADMAP goal 60: a graph saved for one
    /// toolchain/config binding is refused under another, and a graph whose
    /// binding header was rewritten fails the MAC.
    #[test]
    fn graph_cache_is_bound_to_toolchain_and_config() {
        let dir = std::env::temp_dir().join(format!("pp_graph_bind_{}", std::process::id()));
        let path = dir.join("module_graph.bin");
        let mut graph = SerializableModuleGraph::new();
        graph.add_module(0, PathBuf::from("/src/a.ts"), ModuleKind::TypeScript, 100);
        graph
            .save_to_disk_bound(&path, "pledgepack 0.6.0 config A")
            .unwrap();
        assert!(
            SerializableModuleGraph::load_from_disk_bound(&path, "pledgepack 0.6.0 config A")
                .is_ok()
        );
        let err = SerializableModuleGraph::load_from_disk_bound(&path, "pledgepack 0.7.0 config A")
            .err()
            .unwrap()
            .to_string();
        assert!(
            err.contains("another pledgepack version or config"),
            "{err}"
        );
        assert!(
            SerializableModuleGraph::load_from_disk_bound(&path, "pledgepack 0.6.0 config B")
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

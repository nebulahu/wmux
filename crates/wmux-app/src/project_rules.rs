use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

pub const MAX_COMBINED_RULES_BYTES: usize = 16 * 1024;
const MAX_RULE_FILE_BYTES: u64 = 64 * 1024;
const MAX_CACHED_RULE_DIRS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
}

#[derive(Debug, Clone)]
struct CachedRulesEntry {
    stamps: Vec<FileStamp>,
    loaded: LoadedProjectRules,
}

fn rules_cache() -> &'static Mutex<HashMap<PathBuf, CachedRulesEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedRulesEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadedProjectRules {
    pub sources: Vec<PathBuf>,
    pub combined_prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectWorkflow {
    pub name: String,
    pub description: String,
    pub command: String,
}

/// Finds the nearest enclosing repository root (directory containing `.git`) walking upward
/// at most `max_depth` levels from `start_dir`. Falls back to `start_dir` itself.
pub fn find_project_root(start_dir: &Path, max_depth: usize) -> PathBuf {
    let mut cur = start_dir;
    for _ in 0..=max_depth {
        if cur.join(".git").exists() || cur.join(".wmux.toml").exists() {
            return cur.to_path_buf();
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent;
    }
    start_dir.to_path_buf()
}

/// Discovers and concatenates project-level AI rules (`AGENTS.md`, `CLAUDE.md`, `.wmux/rules/*.md`)
/// from the repository root (and `start_dir` if nested) with a strict UTF-8-safe byte budget.
pub fn load_project_rules(start_dir: &Path) -> LoadedProjectRules {
    let root = find_project_root(start_dir, 4);
    let mut search_dirs = vec![root.clone()];
    if start_dir != root && start_dir.is_dir() {
        search_dirs.push(start_dir.to_path_buf());
    }

    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut candidate_files: Vec<PathBuf> = Vec::new();

    for dir in &search_dirs {
        for filename in ["AGENTS.md", "CLAUDE.md"] {
            let p = dir.join(filename);
            if p.is_file() {
                let canon = std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                if seen.insert(canon) {
                    candidate_files.push(p);
                }
            }
        }
        let rules_dir = dir.join(".wmux").join("rules");
        if rules_dir.is_dir()
            && let Ok(rd) = std::fs::read_dir(&rules_dir)
        {
            let mut md_files: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                })
                .collect();
            md_files.sort();
            for p in md_files {
                let canon = std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                if seen.insert(canon) {
                    candidate_files.push(p);
                }
            }
        }
    }

    let mut stamps: Vec<FileStamp> = Vec::with_capacity(candidate_files.len());
    for path in &candidate_files {
        if let Ok(meta) = std::fs::metadata(path) {
            stamps.push(FileStamp {
                path: path.clone(),
                len: meta.len(),
                modified: meta.modified().ok(),
            });
        }
    }

    let cache_key = start_dir.to_path_buf();
    if let Ok(cache) = rules_cache().lock()
        && let Some(entry) = cache.get(&cache_key)
        && entry.stamps == stamps
    {
        return entry.loaded.clone();
    }

    let mut sources = Vec::new();
    let mut combined = String::new();
    let mut remaining = MAX_COMBINED_RULES_BYTES;

    for path in candidate_files {
        if remaining < 128 {
            break;
        }
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.len() == 0 || meta.len() > MAX_RULE_FILE_BYTES {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let header = format!("### 项目规则：{rel}\n");
        if header.len() >= remaining {
            break;
        }
        remaining -= header.len();
        let body = if trimmed.len() <= remaining {
            remaining -= trimmed.len();
            trimmed.to_string()
        } else {
            let cut = floor_char_boundary(trimmed, remaining.saturating_sub(32));
            remaining = 0;
            format!("{}\n...(已截断)", &trimmed[..cut])
        };
        if !combined.is_empty() {
            combined.push_str("\n\n");
        }
        combined.push_str(&header);
        combined.push_str(&body);
        sources.push(path);
    }

    let loaded = LoadedProjectRules {
        sources,
        combined_prompt: combined,
    };
    if let Ok(mut cache) = rules_cache().lock() {
        if cache.len() >= MAX_CACHED_RULE_DIRS && !cache.contains_key(&cache_key) {
            cache.clear();
        }
        cache.insert(
            cache_key,
            CachedRulesEntry {
                stamps,
                loaded: loaded.clone(),
            },
        );
    }
    loaded
}

/// Loads optional `[[workflows]]` entries from `.wmux.toml` (and `.wmux/workflows/*.toml`)
/// so users can invoke reusable parameterized commands via `/<name>` in `WarpInput`.
pub fn load_project_workflows(start_dir: &Path) -> Vec<ProjectWorkflow> {
    let root = find_project_root(start_dir, 4);
    let mut workflows = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();

    let parse_workflows_from = |path: &Path,
                                out: &mut Vec<ProjectWorkflow>,
                                seen: &mut HashSet<String>| {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return;
        };
        let Ok(val) = toml::from_str::<toml::Value>(&raw) else {
            return;
        };
        let Some(arr) = val.get("workflows").and_then(|v| v.as_array()) else {
            return;
        };
        for item in arr {
            let Some(tbl) = item.as_table() else {
                continue;
            };
            let name = tbl
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .trim_start_matches('/')
                .to_string();
            let command = tbl
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if name.is_empty() || command.is_empty() {
                continue;
            }
            let key = name.to_ascii_lowercase();
            if !seen.insert(key) {
                continue;
            }
            let description = tbl
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("项目自定义工作流")
                .trim()
                .to_string();
            out.push(ProjectWorkflow {
                name,
                description,
                command,
            });
        }
    };

    let wmux_toml = root.join(".wmux.toml");
    if wmux_toml.is_file() {
        parse_workflows_from(&wmux_toml, &mut workflows, &mut seen_names);
    }

    let wf_dir = root.join(".wmux").join("workflows");
    if wf_dir.is_dir()
        && let Ok(rd) = std::fs::read_dir(&wf_dir)
    {
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
            })
            .collect();
        files.sort();
        for f in files {
            parse_workflows_from(&f, &mut workflows, &mut seen_names);
        }
    }

    workflows
}

/// Expands a workflow command template replacing `{{args}}` / `{{arg}}` with user-provided arguments.
pub fn expand_workflow_command(template: &str, args: &str) -> String {
    let trimmed_args = args.trim();
    if template.contains("{{args}}") || template.contains("{{arg}}") {
        template
            .replace("{{args}}", trimmed_args)
            .replace("{{arg}}", trimmed_args)
            .trim()
            .to_string()
    } else if trimmed_args.is_empty() {
        template.trim().to_string()
    } else {
        format!("{} {trimmed_args}", template.trim())
    }
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

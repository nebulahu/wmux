use crate::project_rules::find_project_root;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const MAX_INDEXED_FILES: usize = 3_000;
const MAX_INDEX_DEPTH: usize = 8;
const MAX_SYMBOL_FILE_BYTES: u64 = 256 * 1024;
const MAX_SYMBOLS_TOTAL: usize = 20_000;
const INDEX_CACHE_TTL: Duration = Duration::from_secs(60);

const IGNORED_INDEX_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".next",
    "dist",
    "build",
    "__pycache__",
    ".venv",
    "venv",
    ".cargo",
    ".idea",
    ".vscode",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolEntry {
    pub name: String,
    pub kind: &'static str,
    pub rel_path: String,
    pub line: usize,
    pub preview: String,
}

#[derive(Debug, Clone)]
pub struct RepoIndex {
    pub root: PathBuf,
    pub files: Vec<String>,
    pub symbols: Vec<SymbolEntry>,
    pub built_at: Instant,
}

impl RepoIndex {
    /// Builds a bounded, Worktree-isolated file & symbol index rooted at `root`.
    pub fn build(root: &Path) -> Self {
        let mut files = Vec::new();
        let mut symbols = Vec::new();
        walk_and_index(root, root, 0, &mut files, &mut symbols);
        files.sort();
        Self {
            root: root.to_path_buf(),
            files,
            symbols,
            built_at: Instant::now(),
        }
    }

    pub fn is_fresh(&self) -> bool {
        self.built_at.elapsed() < INDEX_CACHE_TTL
    }

    /// Ranked fuzzy/substring file path search for `@file` completion and agent lookup.
    pub fn search_files(&self, query: &str, limit: usize) -> Vec<(&str, PathBuf)> {
        let q = query.trim().to_ascii_lowercase();
        let mut scored: Vec<(i32, &str)> = Vec::new();
        for rel in &self.files {
            if q.is_empty() {
                scored.push((0, rel.as_str()));
                if scored.len() >= limit {
                    break;
                }
                continue;
            }
            let rel_lower = rel.to_ascii_lowercase();
            let file_name = rel_lower.rsplit('/').next().unwrap_or(&rel_lower);
            let score = if file_name == q {
                1000
            } else if file_name.starts_with(&q) {
                800 - (file_name.len() as i32)
            } else if file_name.contains(&q) {
                600 - (file_name.len() as i32)
            } else if rel_lower.contains(&q) {
                400 - (rel_lower.len() as i32)
            } else if is_subsequence(&q, &rel_lower) {
                200 - (rel_lower.len() as i32)
            } else {
                continue;
            };
            scored.push((score, rel.as_str()));
        }
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        scored
            .into_iter()
            .take(limit)
            .map(|(_, rel)| (rel, self.root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR))))
            .collect()
    }

    /// Ranked symbol lookup across indexed source files.
    pub fn search_symbols(&self, query: &str, limit: usize) -> Vec<&SymbolEntry> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return self.symbols.iter().take(limit).collect();
        }
        let mut scored: Vec<(i32, &SymbolEntry)> = Vec::new();
        for sym in &self.symbols {
            let name_lower = sym.name.to_ascii_lowercase();
            let score = if name_lower == q {
                1000
            } else if name_lower.starts_with(&q) {
                800 - (name_lower.len() as i32)
            } else if name_lower.contains(&q) {
                550 - (name_lower.len() as i32)
            } else if is_subsequence(&q, &name_lower) {
                250 - (name_lower.len() as i32)
            } else {
                continue;
            };
            scored.push((score, sym));
        }
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.rel_path.cmp(&b.1.rel_path))
                .then_with(|| a.1.line.cmp(&b.1.line))
        });
        scored.into_iter().take(limit).map(|(_, s)| s).collect()
    }
}

static REPO_INDEX_CACHE: OnceLock<Mutex<HashMap<PathBuf, Arc<RepoIndex>>>> = OnceLock::new();

/// Returns a cached (or freshly built) Worktree-isolated `RepoIndex` for the project containing `dir`.
pub fn get_or_build_repo_index(dir: &Path) -> Arc<RepoIndex> {
    let root = find_project_root(dir, 4);
    let key = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    let cache = REPO_INDEX_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(existing) = guard.get(&key)
        && existing.is_fresh()
    {
        return Arc::clone(existing);
    }
    let built = Arc::new(RepoIndex::build(&root));
    if let Ok(mut guard) = cache.lock() {
        // Keep cache bounded across many worktrees.
        if guard.len() >= 16 {
            guard.retain(|_, v| v.is_fresh());
        }
        guard.insert(key, Arc::clone(&built));
    }
    built
}

pub fn format_symbol_search_results(dir: &Path, query: &str, limit: usize) -> String {
    let index = get_or_build_repo_index(dir);
    let matches = index.search_symbols(query, limit.clamp(1, 50));
    if matches.is_empty() {
        return format!(
            "在工作树索引（{}，共 {} 个文件 / {} 个符号）中未找到匹配 `{query}` 的符号。",
            index.root.display(),
            index.files.len(),
            index.symbols.len()
        );
    }
    let mut out = format!(
        "工作树索引（{}，{} 文件 / {} 符号）匹配 `{query}` 共 {} 项：\n",
        index.root.display(),
        index.files.len(),
        index.symbols.len(),
        matches.len()
    );
    for sym in matches {
        out.push_str(&format!(
            "- [{}] `{}` @ `{}:{}` — `{}`\n",
            sym.kind, sym.name, sym.rel_path, sym.line, sym.preview
        ));
    }
    out
}

fn walk_and_index(
    root: &Path,
    dir: &Path,
    depth: usize,
    files: &mut Vec<String>,
    symbols: &mut Vec<SymbolEntry>,
) {
    if depth > MAX_INDEX_DEPTH || files.len() >= MAX_INDEXED_FILES {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if files.len() >= MAX_INDEXED_FILES {
            break;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if IGNORED_INDEX_DIRS.contains(&name.as_str()) {
            continue;
        }
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            if name.starts_with('.') && name != ".wmux" && name != ".github" {
                continue;
            }
            walk_and_index(root, &path, depth + 1, files, symbols);
        } else if ft.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            files.push(rel.clone());
            if symbols.len() < MAX_SYMBOLS_TOTAL
                && let Some(lang) = SourceLang::from_path(&path)
                && fs::metadata(&path).is_ok_and(|m| m.len() <= MAX_SYMBOL_FILE_BYTES)
                && let Ok(content) = fs::read_to_string(&path)
            {
                extract_symbols(&content, &rel, lang, symbols);
            }
        }
    }
}

#[derive(Clone, Copy)]
enum SourceLang {
    Rust,
    TsJs,
    Python,
    Go,
    CFamily,
}

impl SourceLang {
    fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Some(Self::Rust),
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => Some(Self::TsJs),
            "py" => Some(Self::Python),
            "go" => Some(Self::Go),
            "c" | "cc" | "cpp" | "h" | "hpp" | "cs" | "java" => Some(Self::CFamily),
            _ => None,
        }
    }
}

fn extract_symbols(
    content: &str,
    rel_path: &str,
    lang: SourceLang,
    out: &mut Vec<SymbolEntry>,
) {
    for (idx, raw_line) in content.lines().enumerate() {
        if out.len() >= MAX_SYMBOLS_TOTAL {
            break;
        }
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') {
            continue;
        }
        let parsed: Option<(&'static str, &str)> = match lang {
            SourceLang::Rust => parse_rust_symbol(trimmed),
            SourceLang::TsJs => parse_tsjs_symbol(trimmed),
            SourceLang::Python => parse_python_symbol(trimmed),
            SourceLang::Go => parse_go_symbol(trimmed),
            SourceLang::CFamily => parse_cfamily_symbol(trimmed),
        };
        if let Some((kind, name)) = parsed
            && is_valid_ident(name)
        {
            let preview: String = trimmed.chars().take(88).collect();
            out.push(SymbolEntry {
                name: name.to_string(),
                kind,
                rel_path: rel_path.to_string(),
                line: idx + 1,
                preview,
            });
        }
    }
}

fn parse_rust_symbol(line: &str) -> Option<(&'static str, &str)> {
    let mut rest = line;
    if let Some(after_pub) = rest.strip_prefix("pub") {
        let after_pub = after_pub.trim_start();
        if after_pub.starts_with('(') {
            let close = after_pub.find(')')?;
            rest = after_pub[close + 1..].trim_start();
        } else if line.starts_with("pub ") {
            rest = after_pub;
        }
    }
    for prefix in ["async ", "unsafe ", "const ", "extern \"C\" "] {
        if let Some(r) = rest.strip_prefix(prefix) {
            rest = r.trim_start();
        }
    }
    for (kw, kind) in [
        ("fn ", "fn"),
        ("struct ", "struct"),
        ("enum ", "enum"),
        ("trait ", "trait"),
        ("type ", "type"),
        ("mod ", "mod"),
    ] {
        if let Some(after) = rest.strip_prefix(kw) {
            return Some((kind, take_ident(after)));
        }
    }
    None
}

fn parse_tsjs_symbol(line: &str) -> Option<(&'static str, &str)> {
    let mut rest = line;
    for prefix in ["export ", "default ", "declare ", "abstract ", "async "] {
        if let Some(r) = rest.strip_prefix(prefix) {
            rest = r.trim_start();
        }
    }
    for (kw, kind) in [
        ("function ", "fn"),
        ("class ", "class"),
        ("interface ", "interface"),
        ("type ", "type"),
        ("enum ", "enum"),
    ] {
        if let Some(after) = rest.strip_prefix(kw) {
            return Some((kind, take_ident(after)));
        }
    }
    if line.starts_with("export const ")
        && let Some(after) = line.strip_prefix("export const ")
    {
        return Some(("const", take_ident(after)));
    }
    None
}

fn parse_python_symbol(line: &str) -> Option<(&'static str, &str)> {
    let rest = line.strip_prefix("async ").unwrap_or(line);
    if let Some(after) = rest.strip_prefix("def ") {
        return Some(("fn", take_ident(after)));
    }
    if let Some(after) = rest.strip_prefix("class ") {
        return Some(("class", take_ident(after)));
    }
    None
}

fn parse_go_symbol(line: &str) -> Option<(&'static str, &str)> {
    if let Some(after) = line.strip_prefix("func ") {
        let after = after.trim_start();
        let name_part = if after.starts_with('(') {
            let close = after.find(')')?;
            after[close + 1..].trim_start()
        } else {
            after
        };
        return Some(("fn", take_ident(name_part)));
    }
    if let Some(after) = line.strip_prefix("type ") {
        return Some(("type", take_ident(after)));
    }
    None
}

fn parse_cfamily_symbol(line: &str) -> Option<(&'static str, &str)> {
    let mut rest = line;
    for prefix in [
        "public ",
        "private ",
        "protected ",
        "internal ",
        "static ",
        "sealed ",
        "abstract ",
    ] {
        if let Some(r) = rest.strip_prefix(prefix) {
            rest = r.trim_start();
        }
    }
    for (kw, kind) in [
        ("class ", "class"),
        ("struct ", "struct"),
        ("interface ", "interface"),
        ("enum ", "enum"),
    ] {
        if let Some(after) = rest.strip_prefix(kw) {
            return Some((kind, take_ident(after)));
        }
    }
    None
}

fn take_ident(s: &str) -> &str {
    let s = s.trim_start();
    let end = s
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(s.len());
    &s[..end]
}

fn is_valid_ident(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 96
        && s.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut h_chars = haystack.chars();
    for nc in needle.chars() {
        if !h_chars.any(|hc| hc == nc) {
            return false;
        }
    }
    true
}

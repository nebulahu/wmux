use crate::client::DaemonClient;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use wmux_protocol::ipc::{ClientRequest, ServerResponse};
use wmux_protocol::layout::{SplitAxis, SplitBranch};
use wmux_protocol::model::{PaneId, TabId, WorkspaceId};

pub const PROJECT_CONFIG_FILENAME: &str = ".wmux.toml";
const MAX_PROJECT_CONFIG_BYTES: u64 = 256 * 1024;
pub const MAX_PROJECT_PANES: usize = 16;

/// Pure-Rust FIPS 180-4 SHA-256 digest (hex-encoded lowercase), zero external crates/DLLs.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{word:08x}");
    }
    hex
}

fn contains_forbidden_control_char(s: &str) -> bool {
    s.chars().any(|c| {
        let code = c as u32;
        // Reject C0/C1 control chars (including ESC \x1b, CR \r, LF \n, BS \x08, NUL) except tab,
        // plus Unicode Bidi override characters used for terminal/UI spoofing.
        (c.is_control() && c != '\t')
            || (0x202A..=0x202E).contains(&code)
            || (0x2066..=0x2069).contains(&code)
    })
}

fn validate_safe_text_field(field_name: &str, raw: Option<String>) -> Result<Option<String>> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if contains_forbidden_control_char(trimmed) {
        bail!(".wmux.toml 字段 `{field_name}` 包含非法的控制字符、转义序列或换行符");
    }
    Ok(Some(trimmed.to_string()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneSpec {
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub shell: Option<String>,
    pub startup_command: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupCommandPreview {
    pub label: String,
    pub resolved_cwd: PathBuf,
    pub shell: Option<String>,
    pub command: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProjectLayoutNode {
    Pane(PaneSpec),
    Split {
        axis: SplitAxis,
        ratio: f32,
        first: Box<ProjectLayoutNode>,
        second: Box<ProjectLayoutNode>,
    },
}

impl ProjectLayoutNode {
    pub fn pane_count(&self) -> usize {
        match self {
            Self::Pane(_) => 1,
            Self::Split { first, second, .. } => first.pane_count() + second.pane_count(),
        }
    }

    pub fn first_pane(&self) -> &PaneSpec {
        match self {
            Self::Pane(spec) => spec,
            Self::Split { first, .. } => first.first_pane(),
        }
    }

    fn collect_commands(&self, idx: &mut usize, out: &mut Vec<(String, String)>) {
        match self {
            Self::Pane(spec) => {
                *idx += 1;
                if let Some(cmd) = spec.startup_command.as_deref().map(str::trim)
                    && !cmd.is_empty()
                {
                    let label = spec
                        .title
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("分屏 #{}", *idx));
                    out.push((label, cmd.to_string()));
                }
            }
            Self::Split { first, second, .. } => {
                first.collect_commands(idx, out);
                second.collect_commands(idx, out);
            }
        }
    }

    fn collect_previews(
        &self,
        plan: &LoadedProjectConfig,
        idx: &mut usize,
        out: &mut Vec<StartupCommandPreview>,
    ) {
        match self {
            Self::Pane(spec) => {
                *idx += 1;
                if let Some(cmd) = spec.startup_command.as_deref().map(str::trim)
                    && !cmd.is_empty()
                {
                    let label = spec
                        .title
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("分屏 #{}", *idx));
                    let resolved_cwd = plan
                        .resolve_pane_cwd(spec)
                        .unwrap_or_else(|_| plan.project_root.clone());
                    out.push(StartupCommandPreview {
                        label,
                        resolved_cwd,
                        shell: spec.shell.clone(),
                        command: cmd.to_string(),
                    });
                }
            }
            Self::Split { first, second, .. } => {
                first.collect_previews(plan, idx, out);
                second.collect_previews(plan, idx, out);
            }
        }
    }

    fn validate_all_cwds(&self, root: &Path) -> Result<()> {
        match self {
            Self::Pane(spec) => {
                let _ = resolve_cwd_within_root(root, spec.cwd.as_deref())?;
                Ok(())
            }
            Self::Split { first, second, .. } => {
                first.validate_all_cwds(root)?;
                second.validate_all_cwds(root)
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawProjectConfig {
    name: Option<String>,
    layout: Option<RawLayoutNode>,
    #[serde(default)]
    panes: Vec<RawFlatPane>,
}

#[derive(Debug, Deserialize)]
struct RawLayoutNode {
    axis: Option<String>,
    ratio: Option<f32>,
    first: Option<Box<RawLayoutNode>>,
    second: Option<Box<RawLayoutNode>>,
    title: Option<String>,
    cwd: Option<String>,
    shell: Option<String>,
    startup_command: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawFlatPane {
    title: Option<String>,
    cwd: Option<String>,
    shell: Option<String>,
    startup_command: Option<String>,
    split: Option<String>,
    ratio: Option<f32>,
}

fn parse_axis(raw: &str) -> Result<SplitAxis> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "horizontal" | "right" | "h" => Ok(SplitAxis::Horizontal),
        "vertical" | "down" | "v" => Ok(SplitAxis::Vertical),
        other => bail!("无效的分屏方向 `{other}`，仅支持 horizontal/right 或 vertical/down"),
    }
}

fn build_pane_spec(
    title: Option<String>,
    cwd: Option<String>,
    shell: Option<String>,
    startup_command: Option<String>,
) -> Result<PaneSpec> {
    Ok(PaneSpec {
        title: validate_safe_text_field("title", title)?,
        cwd: validate_safe_text_field("cwd", cwd)?,
        shell: validate_safe_text_field("shell", shell)?,
        startup_command: validate_safe_text_field("startup_command", startup_command)?,
    })
}

fn convert_raw_layout(node: RawLayoutNode, depth: usize) -> Result<ProjectLayoutNode> {
    if depth > 12 {
        bail!(".wmux.toml 分屏嵌套深度超过限制（最多 12 层）");
    }
    if node.axis.is_some() || node.first.is_some() || node.second.is_some() {
        let axis = parse_axis(node.axis.as_deref().unwrap_or("horizontal"))?;
        let ratio = node.ratio.unwrap_or(0.5);
        if !ratio.is_finite() {
            bail!(".wmux.toml 分屏比例 ratio 必须是有限数值");
        }
        let first = node
            .first
            .ok_or_else(|| anyhow::anyhow!(".wmux.toml Split 节点缺少 first 子节点"))?;
        let second = node
            .second
            .ok_or_else(|| anyhow::anyhow!(".wmux.toml Split 节点缺少 second 子节点"))?;
        Ok(ProjectLayoutNode::Split {
            axis,
            ratio: ratio.clamp(0.15, 0.85),
            first: Box::new(convert_raw_layout(*first, depth + 1)?),
            second: Box::new(convert_raw_layout(*second, depth + 1)?),
        })
    } else {
        Ok(ProjectLayoutNode::Pane(build_pane_spec(
            node.title,
            node.cwd,
            node.shell,
            node.startup_command,
        )?))
    }
}

fn convert_flat_panes(panes: Vec<RawFlatPane>) -> Result<ProjectLayoutNode> {
    let mut iter = panes.into_iter();
    let first_raw = iter
        .next()
        .ok_or_else(|| anyhow::anyhow!(".wmux.toml 至少需要声明一个分屏"))?;
    let mut tree = ProjectLayoutNode::Pane(build_pane_spec(
        first_raw.title,
        first_raw.cwd,
        first_raw.shell,
        first_raw.startup_command,
    )?);

    for p in iter {
        let axis = parse_axis(p.split.as_deref().unwrap_or("right"))?;
        let ratio = p.ratio.unwrap_or(0.5);
        if !ratio.is_finite() {
            bail!(".wmux.toml 分屏比例 ratio 必须是有限数值");
        }
        let leaf = ProjectLayoutNode::Pane(build_pane_spec(
            p.title,
            p.cwd,
            p.shell,
            p.startup_command,
        )?);
        tree = ProjectLayoutNode::Split {
            axis,
            ratio: ratio.clamp(0.15, 0.85),
            first: Box::new(tree),
            second: Box::new(leaf),
        };
    }
    Ok(tree)
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoadedProjectConfig {
    pub project_root: PathBuf,
    pub config_path: PathBuf,
    pub sha256_hex: String,
    pub workspace_name: String,
    pub root_node: ProjectLayoutNode,
}

impl LoadedProjectConfig {
    pub fn load_from_dir(dir: &Path) -> Result<Option<Self>> {
        let root = canonical_or_normalized(dir);
        let config_path = root.join(PROJECT_CONFIG_FILENAME);
        let file = match std::fs::File::open(&config_path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(anyhow::Error::new(e)
                    .context(format!("读取 {} 失败", config_path.display())));
            }
        };
        // Single-open bounded read (eliminates stat-then-read TOCTOU against 256 KiB cap).
        let mut raw_bytes = Vec::new();
        file.take(MAX_PROJECT_CONFIG_BYTES + 1)
            .read_to_end(&mut raw_bytes)
            .with_context(|| format!("读取 {} 失败", config_path.display()))?;
        if (raw_bytes.len() as u64) > MAX_PROJECT_CONFIG_BYTES {
            bail!("{} 超过 256 KiB 安全上限", config_path.display());
        }

        let sha256 = sha256_hex(&raw_bytes);
        let raw_str = std::str::from_utf8(&raw_bytes)
            .with_context(|| format!("{} 必须是合法 UTF-8 编码", config_path.display()))?;
        let parsed: RawProjectConfig = toml::from_str(raw_str)
            .with_context(|| format!("解析 {} 失败", config_path.display()))?;

        let root_node = if let Some(layout) = parsed.layout {
            convert_raw_layout(layout, 0)?
        } else if !parsed.panes.is_empty() {
            convert_flat_panes(parsed.panes)?
        } else {
            ProjectLayoutNode::Pane(PaneSpec {
                title: None,
                cwd: Some(".".to_string()),
                shell: None,
                startup_command: None,
            })
        };

        let pane_count = root_node.pane_count();
        if pane_count > MAX_PROJECT_PANES {
            bail!(
                ".wmux.toml 声明了 {pane_count} 个分屏，超过单工作区安全上限（最多 {MAX_PROJECT_PANES} 个）"
            );
        }

        // Enforce that every pane `cwd` stays strictly within `project_root` (no absolute/UNC/`..`/symlink escape).
        root_node.validate_all_cwds(&root)?;

        let default_name = root
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("project")
            .to_string();
        let workspace_name =
            validate_safe_text_field("name", parsed.name)?.unwrap_or(default_name);

        Ok(Some(Self {
            project_root: root,
            config_path,
            sha256_hex: sha256,
            workspace_name,
            root_node,
        }))
    }

    pub fn startup_commands(&self) -> Vec<(String, String)> {
        let mut idx = 0usize;
        let mut out = Vec::new();
        self.root_node.collect_commands(&mut idx, &mut out);
        out
    }

    pub fn startup_command_previews(&self) -> Vec<StartupCommandPreview> {
        let mut idx = 0usize;
        let mut out = Vec::new();
        self.root_node.collect_previews(self, &mut idx, &mut out);
        out
    }

    pub fn has_startup_commands(&self) -> bool {
        !self.startup_commands().is_empty()
    }

    pub fn resolve_pane_cwd(&self, spec: &PaneSpec) -> Result<PathBuf> {
        resolve_cwd_within_root(&self.project_root, spec.cwd.as_deref())
    }
}

fn is_path_within_root(target: &Path, root: &Path) -> bool {
    if cfg!(windows) {
        let t: Vec<String> = target
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        let r: Vec<String> = root
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        !r.is_empty() && t.len() >= r.len() && t[..r.len()] == r[..]
    } else {
        target.starts_with(root)
    }
}

fn resolve_cwd_within_root(root: &Path, raw_cwd: Option<&str>) -> Result<PathBuf> {
    let Some(rel) = raw_cwd.map(str::trim).filter(|s| !s.is_empty() && *s != ".") else {
        return Ok(root.to_path_buf());
    };
    if rel.starts_with(r"\\") || rel.starts_with("//") {
        bail!(".wmux.toml 禁止使用 UNC 远程路径作为 pane cwd: `{rel}`");
    }
    let p = Path::new(rel);
    if p.is_absolute()
        || p.components()
            .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
    {
        bail!(".wmux.toml 的 pane cwd 必须是相对项目根目录的路径: `{rel}`");
    }
    let resolved = canonical_or_normalized(&root.join(p));
    let norm_root = canonical_or_normalized(root);
    if !is_path_within_root(&resolved, &norm_root) {
        bail!(
            ".wmux.toml 的 pane cwd `{rel}` 超出项目根目录范围（安全拦截）"
        );
    }
    Ok(resolved)
}

fn strip_win_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        return PathBuf::from(stripped);
    }
    p
}

pub fn canonical_or_normalized(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return strip_win_verbatim(canon);
    }
    let mut prefix_or_root_depth = 0usize;
    let mut out = PathBuf::new();
    let mut normal_depth = 0usize;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => {
                out.push(p.as_os_str());
                prefix_or_root_depth += 1;
            }
            Component::RootDir => {
                out.push(comp.as_os_str());
                prefix_or_root_depth += 1;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_depth > 0 {
                    out.pop();
                    normal_depth -= 1;
                } else if prefix_or_root_depth == 0 {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(seg) => {
                out.push(seg);
                normal_depth += 1;
            }
        }
    }

    // Walk up to nearest existing ancestor and canonicalize it so symlinked parents resolve cleanly.
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = out.as_path();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            let mut resolved = strip_win_verbatim(canon_parent);
            for seg in tail.into_iter().rev() {
                resolved.push(seg);
            }
            return resolved;
        }
        cur = parent;
    }

    out
}

fn normalized_trust_key(root: &Path) -> String {
    let norm = canonical_or_normalized(root);
    let raw = norm.to_string_lossy();
    if cfg!(windows) {
        raw.trim_end_matches(['\\', '/']).to_ascii_lowercase()
    } else {
        raw.trim_end_matches('/').to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrustedProjectEntry {
    pub sha256: String,
    pub trusted_at_unix: u64,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct TrustedProjectsStore {
    #[serde(default)]
    pub entries: BTreeMap<String, TrustedProjectEntry>,
}

impl TrustedProjectsStore {
    pub fn default_path() -> Result<PathBuf> {
        let base = dirs::config_dir()
            .ok_or_else(|| anyhow::anyhow!("无法定位系统配置目录 (%APPDATA%)，拒绝使用当前目录"))?;
        Ok(base.join("wmux").join("trusted_projects.json"))
    }

    pub fn load_default() -> Result<Self> {
        let path = Self::default_path()?;
        Self::load_from_path(&path)
    }

    /// Loads `trusted_projects.json`. Returns an empty store ONLY when the file does not exist;
    /// fails closed on read or JSON corruption errors so existing trust records are never wiped.
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let raw = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(anyhow::Error::new(e)
                    .context(format!("读取信任列表 `{}` 失败", path.display())));
            }
        };
        serde_json::from_str(&raw)
            .with_context(|| format!("解析信任列表 `{}` 失败（已拒绝覆盖以保护现有记录）", path.display()))
    }

    pub fn save_default(&self) -> Result<()> {
        let path = Self::default_path()?;
        self.save_to_path(&path)
    }

    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let payload = serde_json::to_vec_pretty(self)?;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = path.with_extension(format!("tmp.{}.{nonce}", std::process::id()));
        std::fs::write(&tmp, &payload)?;

        // Retry atomic rename briefly on Windows sharing locks; always clean up temp file on error.
        let mut last_err = None;
        for attempt in 0..4 {
            match std::fs::rename(&tmp, path) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last_err = Some(e);
                    if cfg!(windows) && path.exists() {
                        // On Windows `std::fs::rename` fails if destination exists across some FS;
                        // remove+rename inside retry loop or overwrite cleanly.
                        if std::fs::remove_file(path).is_ok()
                            && std::fs::rename(&tmp, path).is_ok()
                        {
                            return Ok(());
                        }
                    }
                    std::thread::sleep(Duration::from_millis(25 * (attempt + 1)));
                }
            }
        }
        let write_res = std::fs::write(path, &payload);
        let _ = std::fs::remove_file(&tmp);
        if let Err(e) = write_res {
            return Err(anyhow::Error::new(last_err.unwrap_or(e))
                .context(format!("保存信任列表 `{}` 失败", path.display())));
        }
        Ok(())
    }

    pub fn is_trusted(&self, root: &Path, sha256_hex: &str) -> bool {
        let key = normalized_trust_key(root);
        self.entries
            .get(&key)
            .is_some_and(|entry| entry.sha256.eq_ignore_ascii_case(sha256_hex))
    }

    pub fn trust(&mut self, root: &Path, sha256_hex: &str) {
        let key = normalized_trust_key(root);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.entries.insert(
            key,
            TrustedProjectEntry {
                sha256: sha256_hex.to_ascii_lowercase(),
                trusted_at_unix: now,
            },
        );
    }

    pub fn revoke(&mut self, root: &Path) -> bool {
        let key = normalized_trust_key(root);
        self.entries.remove(&key).is_some()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProjectUpReport {
    pub workspace_id: WorkspaceId,
    pub tab_id: TabId,
    pub workspace_name: String,
    pub pane_ids: Vec<PaneId>,
    pub commands_executed: usize,
}

/// Orchestrates a complete workspace layout in `wmuxd` from a parsed `.wmux.toml`.
/// `startup_command`s are ONLY sent when `run_startup_commands == true`.
pub async fn execute_project_plan(
    client: &DaemonClient,
    plan: &LoadedProjectConfig,
    run_startup_commands: bool,
    default_shell: Option<String>,
) -> Result<ProjectUpReport> {
    let first_spec = plan.root_node.first_pane();
    let first_cwd = plan.resolve_pane_cwd(first_spec)?.to_string_lossy().into_owned();
    let first_shell = first_spec.shell.clone().or_else(|| default_shell.clone());

    let (ws_id, tab_id, initial_pane_id) = match client
        .request(ClientRequest::CreateWorkspace {
            name: Some(plan.workspace_name.clone()),
            cwd: Some(first_cwd),
            shell_profile_id: first_shell,
        })
        .await?
    {
        ServerResponse::WorkspaceCreated { workspace, pane } => {
            (workspace.id, workspace.active_tab, pane.id)
        }
        ServerResponse::Error { code, message } => bail!("[{code}] {message}"),
        other => bail!("unexpected CreateWorkspace response: {other:?}"),
    };

    let mut pane_commands: Vec<(PaneId, Option<String>)> = Vec::new();
    let mut pane_ids: Vec<PaneId> = Vec::new();

    if let Err(err) = build_subtree(
        client,
        plan,
        &plan.root_node,
        tab_id,
        initial_pane_id,
        &mut Vec::new(),
        default_shell.as_deref(),
        &mut pane_ids,
        &mut pane_commands,
    )
    .await
    {
        // Roll back partially-built workspace on split failure so no orphan panes leak.
        let _ = client
            .request(ClientRequest::CloseWorkspace {
                workspace_id: ws_id,
            })
            .await;
        return Err(err);
    }

    let mut commands_executed = 0usize;
    if run_startup_commands {
        let to_run: Vec<(PaneId, String)> = pane_commands
            .into_iter()
            .filter_map(|(pid, cmd)| cmd.map(|c| (pid, c)))
            .collect();
        if !to_run.is_empty() {
            tokio::time::sleep(Duration::from_millis(300)).await;
            for (pid, cmd) in to_run {
                let mut data = cmd.into_bytes();
                data.push(b'\r');
                match client
                    .request(ClientRequest::SendInput { pane_id: pid, data })
                    .await?
                {
                    ServerResponse::Error { code, message } => {
                        bail!("向分屏 #{} 发送启动命令失败 [{code}]: {message}", pid.short());
                    }
                    _ => {
                        commands_executed += 1;
                    }
                }
            }
        }
    }

    Ok(ProjectUpReport {
        workspace_id: ws_id,
        tab_id,
        workspace_name: plan.workspace_name.clone(),
        pane_ids,
        commands_executed,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_subtree<'a>(
    client: &'a DaemonClient,
    plan: &'a LoadedProjectConfig,
    node: &'a ProjectLayoutNode,
    tab_id: TabId,
    slot_pane_id: PaneId,
    split_path: &'a mut Vec<SplitBranch>,
    default_shell: Option<&'a str>,
    pane_ids: &'a mut Vec<PaneId>,
    pane_commands: &'a mut Vec<(PaneId, Option<String>)>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + 'a>> {
    Box::pin(async move {
        match node {
            ProjectLayoutNode::Pane(spec) => {
                if let Some(title) = spec.title.as_deref() {
                    let _ = client
                        .request(ClientRequest::SetPaneTitle {
                            pane_id: slot_pane_id,
                            title: title.to_string(),
                        })
                        .await;
                }
                pane_ids.push(slot_pane_id);
                pane_commands.push((slot_pane_id, spec.startup_command.clone()));
                Ok(())
            }
            ProjectLayoutNode::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let second_first_spec = second.first_pane();
                let second_cwd = plan
                    .resolve_pane_cwd(second_first_spec)?
                    .to_string_lossy()
                    .into_owned();
                let second_shell = second_first_spec
                    .shell
                    .clone()
                    .or_else(|| default_shell.map(ToString::to_string));

                let new_pane_id = match client
                    .request(ClientRequest::SplitPane {
                        pane_id: slot_pane_id,
                        axis: *axis,
                        cwd: Some(second_cwd),
                        shell_profile_id: second_shell,
                    })
                    .await?
                {
                    ServerResponse::PaneCreated { pane } => pane.id,
                    ServerResponse::Error { code, message } => bail!("[{code}] {message}"),
                    other => bail!("unexpected SplitPane response: {other:?}"),
                };

                if (*ratio - 0.5).abs() > 0.01
                    && let ServerResponse::Error { code, message } = client
                        .request(ClientRequest::ResizeSplit {
                            tab_id,
                            path: split_path.clone(),
                            ratio: *ratio,
                        })
                        .await?
                {
                    bail!("设置分屏比例失败 [{code}]: {message}");
                }

                split_path.push(SplitBranch::First);
                build_subtree(
                    client,
                    plan,
                    first,
                    tab_id,
                    slot_pane_id,
                    split_path,
                    default_shell,
                    pane_ids,
                    pane_commands,
                )
                .await?;
                split_path.pop();

                split_path.push(SplitBranch::Second);
                build_subtree(
                    client,
                    plan,
                    second,
                    tab_id,
                    new_pane_id,
                    split_path,
                    default_shell,
                    pane_ids,
                    pane_commands,
                )
                .await?;
                split_path.pop();
                Ok(())
            }
        }
    })
}

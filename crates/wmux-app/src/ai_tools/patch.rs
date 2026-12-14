//! Line-level diffing, TOCTOU-checked atomic file patching, and safe undo restoration.

use crate::ai::RiskLevel;
use crate::ai_tools::{is_sensitive_filename, is_within_workspace, resolve_target_path};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Delete,
    Insert,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedFilePatch {
    pub path: PathBuf,
    pub is_new_file: bool,
    pub summary: String,
    pub diff_lines: Vec<DiffLine>,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub original_bytes: Option<Vec<u8>>,
    pub new_bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileUndoEntry {
    pub path: PathBuf,
    pub original_bytes: Option<Vec<u8>>,
    pub applied_bytes: Vec<u8>,
    pub label: String,
}

const MAX_EDITABLE_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LCS_WINDOW: usize = 450;

/// Evaluates path trust boundaries for `edit_file` / `write_file`.
/// All file writes require explicit user Diff approval; sensitive files or paths outside the
/// workspace root are elevated to `RiskLevel::Destructive` with a clear warning reason.
pub fn check_write_path_access(
    raw_path: &str,
    workspace_root: Option<&Path>,
) -> (PathBuf, RiskLevel, Option<String>) {
    let resolved = resolve_target_path(raw_path, workspace_root);
    if is_sensitive_filename(&resolved) {
        return (
            resolved,
            RiskLevel::Destructive,
            Some("目标文件疑似密钥或凭证文件，请谨慎确认写入内容".to_string()),
        );
    }
    match workspace_root {
        Some(ws_root) if !is_within_workspace(&resolved, ws_root) => (
            resolved,
            RiskLevel::Destructive,
            Some(format!(
                "写入路径位于当前工作区目录（{}）以外",
                ws_root.display()
            )),
        ),
        None => (
            resolved,
            RiskLevel::Destructive,
            Some("当前工作区未绑定根目录，写入本地路径请仔细核对".to_string()),
        ),
        Some(_) => (resolved, RiskLevel::Caution, None),
    }
}

/// Computes compact line-level unified diff hunks (with 3 context lines around edits).
pub fn compute_line_diff(old_text: &str, new_text: &str) -> Vec<DiffLine> {
    let old_norm = old_text.replace("\r\n", "\n");
    let new_norm = new_text.replace("\r\n", "\n");
    fn split_lines(s: &str) -> Vec<&str> {
        if s.is_empty() {
            Vec::new()
        } else {
            s.strip_suffix('\n').unwrap_or(s).split('\n').collect()
        }
    }
    let old_lines: Vec<&str> = split_lines(&old_norm);
    let new_lines: Vec<&str> = split_lines(&new_norm);

    // Strip common prefix and suffix so localized edits in huge files stay O(changed).
    let mut prefix = 0usize;
    let min_len = old_lines.len().min(new_lines.len());
    while prefix < min_len && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < (old_lines.len() - prefix)
        && suffix < (new_lines.len() - prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid = &old_lines[prefix..old_lines.len() - suffix];
    let new_mid = &new_lines[prefix..new_lines.len() - suffix];

    let mut all_ops: Vec<DiffLine> = Vec::new();
    const CTX: usize = 3;

    // Leading context lines before the first change.
    let lead_start = prefix.saturating_sub(CTX);
    for (idx, line) in old_lines.iter().enumerate().take(prefix).skip(lead_start) {
        all_ops.push(DiffLine {
            kind: DiffLineKind::Context,
            old_line: Some(idx + 1),
            new_line: Some(idx + 1),
            text: (*line).to_string(),
        });
    }

    if old_mid.len() <= MAX_LCS_WINDOW && new_mid.len() <= MAX_LCS_WINDOW {
        let m = old_mid.len();
        let n = new_mid.len();
        let stride = n + 1;
        let mut dp = vec![0u32; (m + 1) * stride];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[i * stride + j] = if old_mid[i] == new_mid[j] {
                    dp[(i + 1) * stride + (j + 1)] + 1
                } else {
                    dp[(i + 1) * stride + j].max(dp[i * stride + (j + 1)])
                };
            }
        }
        let mut i = 0usize;
        let mut j = 0usize;
        while i < m && j < n {
            if old_mid[i] == new_mid[j] {
                all_ops.push(DiffLine {
                    kind: DiffLineKind::Context,
                    old_line: Some(prefix + i + 1),
                    new_line: Some(prefix + j + 1),
                    text: old_mid[i].to_string(),
                });
                i += 1;
                j += 1;
            } else if dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)] {
                all_ops.push(DiffLine {
                    kind: DiffLineKind::Delete,
                    old_line: Some(prefix + i + 1),
                    new_line: None,
                    text: old_mid[i].to_string(),
                });
                i += 1;
            } else {
                all_ops.push(DiffLine {
                    kind: DiffLineKind::Insert,
                    old_line: None,
                    new_line: Some(prefix + j + 1),
                    text: new_mid[j].to_string(),
                });
                j += 1;
            }
        }
        while i < m {
            all_ops.push(DiffLine {
                kind: DiffLineKind::Delete,
                old_line: Some(prefix + i + 1),
                new_line: None,
                text: old_mid[i].to_string(),
            });
            i += 1;
        }
        while j < n {
            all_ops.push(DiffLine {
                kind: DiffLineKind::Insert,
                old_line: None,
                new_line: Some(prefix + j + 1),
                text: new_mid[j].to_string(),
            });
            j += 1;
        }
    } else {
        for (i, line) in old_mid.iter().enumerate() {
            all_ops.push(DiffLine {
                kind: DiffLineKind::Delete,
                old_line: Some(prefix + i + 1),
                new_line: None,
                text: (*line).to_string(),
            });
        }
        for (j, line) in new_mid.iter().enumerate() {
            all_ops.push(DiffLine {
                kind: DiffLineKind::Insert,
                old_line: None,
                new_line: Some(prefix + j + 1),
                text: (*line).to_string(),
            });
        }
    }

    // Trailing context lines after the last change.
    let trail_count = suffix.min(CTX);
    let old_tail_start = old_lines.len() - suffix;
    let new_tail_start = new_lines.len() - suffix;
    for k in 0..trail_count {
        all_ops.push(DiffLine {
            kind: DiffLineKind::Context,
            old_line: Some(old_tail_start + k + 1),
            new_line: Some(new_tail_start + k + 1),
            text: old_lines[old_tail_start + k].to_string(),
        });
    }

    // Fold runs of >6 consecutive unchanged context lines between distant hunks so all edit hunks
    // stay visible inside compact approval previews.
    let mut folded = Vec::with_capacity(all_ops.len());
    let mut i = 0;
    while i < all_ops.len() {
        if all_ops[i].kind != DiffLineKind::Context {
            folded.push(all_ops[i].clone());
            i += 1;
            continue;
        }
        let start = i;
        while i < all_ops.len() && all_ops[i].kind == DiffLineKind::Context {
            i += 1;
        }
        let run_len = i - start;
        if run_len > 6 {
            folded.extend_from_slice(&all_ops[start..start + 3]);
            folded.push(DiffLine {
                kind: DiffLineKind::Context,
                old_line: None,
                new_line: None,
                text: format!("··· （折叠 {} 行未变更上下文） ···", run_len - 6),
            });
            folded.extend_from_slice(&all_ops[i - 3..i]);
        } else {
            folded.extend_from_slice(&all_ops[start..i]);
        }
    }
    folded
}

fn read_editable_utf8(path: &Path) -> Result<(Vec<u8>, bool, bool, String), String> {
    let meta = fs::metadata(path).map_err(|e| format!("读取文件元数据失败: {e}"))?;
    if meta.is_dir() {
        return Err(format!("`{}` 是目录而非文件", path.display()));
    }
    if meta.len() > MAX_EDITABLE_FILE_BYTES {
        return Err(format!(
            "文件 `{}` 超过 2 MiB 安全编辑上限（{} B）",
            path.display(),
            meta.len()
        ));
    }
    let raw = fs::read(path).map_err(|e| format!("读取文件 `{}` 失败: {e}", path.display()))?;
    if raw.iter().take(4096).any(|&b| b == 0) {
        return Err(format!("拒绝修改二进制文件 `{}`", path.display()));
    }
    let text = std::str::from_utf8(&raw)
        .map_err(|_| format!("文件 `{}` 不是有效 UTF-8 编码，请手动编辑以避免乱码", path.display()))?;
    let has_bom = text.starts_with('\u{feff}');
    let stripped = text.strip_prefix('\u{feff}').unwrap_or(text);
    let use_crlf = stripped.contains("\r\n");
    let normalized = stripped.replace("\r\n", "\n");
    Ok((raw, has_bom, use_crlf, normalized))
}

fn encode_with_style(lf_text: &str, has_bom: bool, use_crlf: bool) -> Vec<u8> {
    let body = if use_crlf {
        lf_text.replace('\n', "\r\n")
    } else {
        lf_text.to_string()
    };
    let mut bytes = Vec::with_capacity(body.len() + if has_bom { 3 } else { 0 });
    if has_bom {
        bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    }
    bytes.extend_from_slice(body.as_bytes());
    bytes
}

pub fn prepare_edit_file(
    path: &Path,
    old_text: &str,
    new_text: &str,
) -> Result<PreparedFilePatch, String> {
    if !path.exists() {
        return Err(format!(
            "文件 `{}` 不存在，新建文件请改用 write_file",
            path.display()
        ));
    }
    if old_text.is_empty() {
        return Err("edit_file 的 old_text 不能为空".to_string());
    }
    let (original_bytes, has_bom, use_crlf, orig_lf) = read_editable_utf8(path)?;
    let old_lf = old_text.replace("\r\n", "\n");
    let new_lf = new_text.replace("\r\n", "\n");

    let match_count = orig_lf.matches(&old_lf).count();
    if match_count == 0 {
        return Err(format!(
            "在 `{}` 中未找到完全匹配的 old_text，请先调用 read_file 核对上下文与缩进",
            path.display()
        ));
    }
    if match_count > 1 {
        return Err(format!(
            "在 `{}` 中找到 {match_count} 处相同的 old_text，请补充更多前后上下文行使其唯一",
            path.display()
        ));
    }

    let updated_lf = orig_lf.replacen(&old_lf, &new_lf, 1);
    let new_bytes = encode_with_style(&updated_lf, has_bom, use_crlf);
    if new_bytes == original_bytes {
        return Err("替换后文件内容无任何变化，无需写入".to_string());
    }
    let diff_lines = compute_line_diff(&orig_lf, &updated_lf);
    let added_lines = diff_lines
        .iter()
        .filter(|l| l.kind == DiffLineKind::Insert)
        .count();
    let removed_lines = diff_lines
        .iter()
        .filter(|l| l.kind == DiffLineKind::Delete)
        .count();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");

    Ok(PreparedFilePatch {
        path: path.to_path_buf(),
        is_new_file: false,
        summary: format!("修改 {file_name} (+{added_lines} / -{removed_lines})"),
        diff_lines,
        added_lines,
        removed_lines,
        original_bytes: Some(original_bytes),
        new_bytes,
    })
}

pub fn prepare_write_file(
    path: &Path,
    content: &str,
    create_only: bool,
) -> Result<PreparedFilePatch, String> {
    let content_lf = content
        .strip_prefix('\u{feff}')
        .unwrap_or(content)
        .replace("\r\n", "\n");
    if path.exists() {
        if create_only {
            return Err(format!("文件 `{}` 已存在", path.display()));
        }
        let (original_bytes, has_bom, use_crlf, orig_lf) = read_editable_utf8(path)?;
        let new_bytes = encode_with_style(&content_lf, has_bom, use_crlf);
        if new_bytes == original_bytes {
            return Err("写入内容与原文件完全一致，无需覆盖".to_string());
        }
        let diff_lines = compute_line_diff(&orig_lf, &content_lf);
        let added_lines = diff_lines
            .iter()
            .filter(|l| l.kind == DiffLineKind::Insert)
            .count();
        let removed_lines = diff_lines
            .iter()
            .filter(|l| l.kind == DiffLineKind::Delete)
            .count();
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file");
        return Ok(PreparedFilePatch {
            path: path.to_path_buf(),
            is_new_file: false,
            summary: format!("覆写 {file_name} (+{added_lines} / -{removed_lines})"),
            diff_lines,
            added_lines,
            removed_lines,
            original_bytes: Some(original_bytes),
            new_bytes,
        });
    }

    let diff_lines = compute_line_diff("", &content_lf);
    let added_lines = diff_lines
        .iter()
        .filter(|l| l.kind == DiffLineKind::Insert)
        .count();
    let new_bytes = encode_with_style(&content_lf, false, false);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    Ok(PreparedFilePatch {
        path: path.to_path_buf(),
        is_new_file: true,
        summary: format!("新建 {file_name} (+{added_lines} 行)"),
        diff_lines,
        added_lines,
        removed_lines: 0,
        original_bytes: None,
        new_bytes,
    })
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("wmux_file");
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(".{fname}.wmux.{}.{nonce}.tmp", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| format!("写入临时文件失败: {e}"))?;
    if fs::rename(&tmp, path).is_err() {
        let res = fs::write(path, bytes).map_err(|e| format!("写入文件 `{}` 失败: {e}", path.display()));
        let _ = fs::remove_file(&tmp);
        res?;
    }
    Ok(())
}

/// Fail-closed TOCTOU freshness check verifying on-disk file state matches the previewed patch.
pub fn check_write_patch_freshness(patch: &PreparedFilePatch) -> Result<(), String> {
    match &patch.original_bytes {
        Some(expected_orig) => {
            let current = fs::read(&patch.path).map_err(|e| {
                format!(
                    "审批失效：等待确认期间文件 `{}` 已不可读或被移除，已取消写入: {e}",
                    patch.path.display()
                )
            })?;
            if &current != expected_orig {
                return Err(format!(
                    "审批失效：等待确认期间文件 `{}` 已被外部修改，为防覆盖已中止写入，请重新读取后重试",
                    patch.path.display()
                ));
            }
            Ok(())
        }
        None => {
            if patch.path.exists() {
                return Err(format!(
                    "审批失效：等待确认期间目标新文件 `{}` 已存在，为防覆盖已中止写入",
                    patch.path.display()
                ));
            }
            Ok(())
        }
    }
}

pub fn apply_prepared_patch(patch: &PreparedFilePatch) -> Result<FileUndoEntry, String> {
    // TOCTOU protection: verify on-disk state matches what was previewed in the Diff card!
    check_write_patch_freshness(patch)?;

    if let Some(parent) = patch.path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建父目录 `{}` 失败: {e}", parent.display()))?;
    }
    atomic_write_bytes(&patch.path, &patch.new_bytes)?;
    Ok(FileUndoEntry {
        path: patch.path.clone(),
        original_bytes: patch.original_bytes.clone(),
        applied_bytes: patch.new_bytes.clone(),
        label: patch.summary.clone(),
    })
}

pub fn undo_file_patch(entry: &FileUndoEntry) -> Result<String, String> {
    // Verify file still matches what the AI patch wrote so we never clobber subsequent manual edits.
    if let Ok(current) = fs::read(&entry.path)
        && current != entry.applied_bytes
    {
        return Err(format!(
            "文件 `{}` 在 AI 写入后已被再次修改，已拒绝盲目撤回以防覆盖您的改动",
            entry.path.display()
        ));
    }
    match &entry.original_bytes {
        Some(orig) => {
            atomic_write_bytes(&entry.path, orig)?;
            Ok(format!("✓ 已撤回并恢复 `{}`", entry.path.display()))
        }
        None => {
            if entry.path.exists() {
                fs::remove_file(&entry.path)
                    .map_err(|e| format!("删除新建文件 `{}` 失败: {e}", entry.path.display()))?;
            }
            Ok(format!("✓ 已撤回并移除新建文件 `{}`", entry.path.display()))
        }
    }
}

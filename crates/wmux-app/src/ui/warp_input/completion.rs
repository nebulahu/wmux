//! History search (substring + fuzzy) and Tab completion (filesystem, CLI subcommands/flags, history).

use crate::ui::warp_input::editor::{
    CompletionItem, CompletionKind, ReverseSearchMatch, clamp_char_boundary, line_byte_bounds_at,
};
use crate::ui::warp_input::shell::ShellKind;
use crate::ui::warp_input::{MAX_COMPLETION_ITEMS, MAX_DIR_SCAN_ENTRIES};
use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};

// =============================================================================
// History Search Engine (Substring + Fuzzy)
// =============================================================================

pub fn search_history(history: &[String], query: &str, limit: usize) -> Vec<ReverseSearchMatch> {
    let trimmed = query.trim();
    let mut results = Vec::new();

    if trimmed.is_empty() {
        for (idx, cmd) in history.iter().enumerate().rev().take(limit) {
            results.push(ReverseSearchMatch {
                history_idx: idx,
                command: cmd.clone(),
                match_ranges: Vec::new(),
                score: idx as i32,
            });
        }
        return results;
    }

    let q_lower = trimmed.to_ascii_lowercase();
    for (idx, cmd) in history.iter().enumerate().rev() {
        if let Some((score, ranges)) = score_history_match(cmd, &q_lower, idx) {
            results.push(ReverseSearchMatch {
                history_idx: idx,
                command: cmd.clone(),
                match_ranges: ranges,
                score,
            });
        }
    }

    results.sort_by(|a, b| b.score.cmp(&a.score).then(b.history_idx.cmp(&a.history_idx)));
    results.truncate(limit);
    results
}

fn score_history_match(
    command: &str,
    query_lower: &str,
    recency_idx: usize,
) -> Option<(i32, Vec<Range<usize>>)> {
    // 1. Direct case-insensitive substring match (using char-safe lowercase scan)
    if let Some(range) = find_case_insensitive_substring(command, query_lower) {
        let mut score = 10_000 + recency_idx as i32;
        if range.start == 0 {
            score += 2_000;
        }
        if range.start == 0 && range.end == command.len() {
            score += 1_000;
        }
        return Some((score, vec![range]));
    }

    // 2. Fuzzy subsequence fallback
    let q_chars: Vec<char> = query_lower.chars().collect();
    if q_chars.is_empty() {
        return None;
    }
    let mut qi = 0usize;
    let mut ranges: Vec<Range<usize>> = Vec::new();
    let mut contiguous_bonus = 0i32;
    let mut last_match_end: Option<usize> = None;

    for (b_idx, ch) in command.char_indices() {
        let target = q_chars[qi];
        let matched = ch.to_lowercase().next() == Some(target);
        if matched {
            let end = b_idx + ch.len_utf8();
            if last_match_end == Some(b_idx) {
                contiguous_bonus += 30;
                if let Some(last) = ranges.last_mut() {
                    last.end = end;
                }
            } else {
                ranges.push(b_idx..end);
            }
            last_match_end = Some(end);
            qi += 1;
            if qi == q_chars.len() {
                let score = 2_000 + contiguous_bonus + recency_idx as i32;
                return Some((score, ranges));
            }
        }
    }

    None
}

fn find_case_insensitive_substring(haystack: &str, needle_lower: &str) -> Option<Range<usize>> {
    let needle_chars: Vec<char> = needle_lower.chars().collect();
    if needle_chars.is_empty() {
        return Some(0..0);
    }
    let hay_chars: Vec<(usize, char)> = haystack.char_indices().collect();
    if needle_chars.len() > hay_chars.len() {
        return None;
    }
    for start in 0..=hay_chars.len() - needle_chars.len() {
        let mut ok = true;
        for (offset, &nc) in needle_chars.iter().enumerate() {
            if hay_chars[start + offset].1.to_lowercase().next() != Some(nc) {
                ok = false;
                break;
            }
        }
        if ok {
            let b_start = hay_chars[start].0;
            let last_pos = start + needle_chars.len() - 1;
            let b_end = hay_chars[last_pos].0 + hay_chars[last_pos].1.len_utf8();
            return Some(b_start..b_end);
        }
    }
    None
}

// =============================================================================
// Lightweight Warp-Style Completion Engine
// =============================================================================

/// Computes filesystem path, CLI subcommand, and history prefix completions for the token at `cursor`.
pub fn compute_completions(
    text: &str,
    cursor: usize,
    cwd: Option<&Path>,
    shell_id: &str,
    history: &[String],
) -> Vec<CompletionItem> {
    let cursor = clamp_char_boundary(text, cursor);
    let (line_start, _) = line_byte_bounds_at(text, cursor);
    let prefix_on_line = &text[line_start..cursor];

    let (token_start_rel, raw_token, open_quote) = extract_active_token(prefix_on_line);
    let token_range = (line_start + token_start_rel)..cursor;
    let unquoted_token = if open_quote.is_some() {
        &raw_token[1..]
    } else {
        raw_token
    };

    let mut out = Vec::new();
    let mut seen_inserts = HashSet::new();

    // 1. CLI subcommand / flag completions (when typing 2nd token or a flag after a known CLI tool)
    let before_token = prefix_on_line[..token_start_rel].trim();
    if !before_token.is_empty() {
        let words: Vec<&str> = before_token.split_whitespace().collect();
        if let Some(&cmd_word) = words.first() {
            let is_subcommand_slot = words.len() == 1 && !unquoted_token.starts_with('-');
            let is_flag_slot = unquoted_token.starts_with('-');
            if is_subcommand_slot || is_flag_slot {
                for (cand, detail) in cli_completions_for(cmd_word, is_flag_slot) {
                    if starts_with_ignore_ascii_case(cand, unquoted_token) {
                        let insert = cand.to_string();
                        if seen_inserts.insert(insert.clone()) {
                            out.push(CompletionItem {
                                label: insert.clone(),
                                insert_text: insert,
                                replace_range: token_range.clone(),
                                kind: CompletionKind::Subcommand,
                                detail: Some(detail.to_string()),
                                attachment: None,
                            });
                        }
                    }
                }
            }
        }
    }

    // 2. Filesystem path completions relative to `cwd` (bounded read, never stalls huge dirs)
    let path_candidates =
        compute_fs_completions(unquoted_token, token_range.clone(), cwd, shell_id);
    for item in path_candidates {
        if seen_inserts.insert(item.insert_text.clone()) {
            out.push(item);
        }
    }

    // 3. History prefix matches (when cursor is at end of a single-line non-empty prefix)
    if cursor == text.len() && !text.contains('\n') && !text.trim().is_empty() {
        let trimmed_prefix = text.trim_start();
        let prefix_lower = trimmed_prefix.to_ascii_lowercase();
        let mut hist_added = 0usize;
        for entry in history.iter().rev() {
            if entry.len() > trimmed_prefix.len()
                && entry.to_ascii_lowercase().starts_with(&prefix_lower)
                && seen_inserts.insert(entry.clone())
            {
                out.push(CompletionItem {
                    label: entry.clone(),
                    insert_text: entry.clone(),
                    replace_range: 0..cursor,
                    kind: CompletionKind::History,
                    detail: Some("历史".to_string()),
                    attachment: None,
                });
                hist_added += 1;
                if hist_added >= 8 {
                    break;
                }
            }
        }
    }

    out.truncate(MAX_COMPLETION_ITEMS);
    out
}

fn extract_active_token(prefix_on_line: &str) -> (usize, &str, Option<char>) {
    let mut in_quote: Option<char> = None;
    let mut token_start = 0usize;
    let mut saw_non_space = false;

    for (idx, ch) in prefix_on_line.char_indices() {
        if let Some(q) = in_quote {
            if ch == q {
                in_quote = None;
            }
        } else if ch == '"' || ch == '\'' {
            if !saw_non_space {
                token_start = idx;
                saw_non_space = true;
            }
            in_quote = Some(ch);
        } else if ch.is_whitespace() || matches!(ch, '|' | ';' | '&') {
            token_start = idx + ch.len_utf8();
            saw_non_space = false;
        } else if !saw_non_space {
            token_start = idx;
            saw_non_space = true;
        }
    }

    let token = &prefix_on_line[token_start..];
    let open_quote = if token.starts_with('"') {
        Some('"')
    } else if token.starts_with('\'') {
        Some('\'')
    } else {
        None
    };
    (token_start, token, open_quote)
}

fn compute_fs_completions(
    token: &str,
    replace_range: Range<usize>,
    cwd: Option<&Path>,
    shell_id: &str,
) -> Vec<CompletionItem> {
    let shell = ShellKind::from_id(shell_id);
    let preferred_sep = if token.contains('/') {
        '/'
    } else if token.contains('\\') {
        '\\'
    } else {
        shell.default_path_separator()
    };

    let (dir_prefix, name_prefix) = match token.rfind(['/', '\\']) {
        Some(pos) => (&token[..=pos], &token[pos + 1..]),
        None => ("", token),
    };

    let search_dir: PathBuf = if dir_prefix == "~/" || dir_prefix == "~\\" {
        let Some(home) = dirs::home_dir() else {
            return Vec::new();
        };
        home
    } else if let Some(rest) = dir_prefix
        .strip_prefix("~/")
        .or_else(|| dir_prefix.strip_prefix("~\\"))
    {
        let Some(home) = dirs::home_dir() else {
            return Vec::new();
        };
        home.join(rest)
    } else if !dir_prefix.is_empty() && Path::new(dir_prefix).is_absolute() {
        PathBuf::from(dir_prefix)
    } else {
        let Some(base) = cwd else {
            return Vec::new();
        };
        if dir_prefix.is_empty() {
            base.to_path_buf()
        } else {
            base.join(dir_prefix)
        }
    };

    let Ok(read_dir) = std::fs::read_dir(&search_dir) else {
        return Vec::new();
    };

    let show_hidden = name_prefix.starts_with('.');
    let mut dirs_found: Vec<(bool, CompletionItem)> = Vec::new();
    let mut files_found: Vec<(bool, CompletionItem)> = Vec::new();

    for entry in read_dir.take(MAX_DIR_SCAN_ENTRIES).flatten() {
        let file_name_os = entry.file_name();
        let Some(name) = file_name_os.to_str() else {
            continue;
        };
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        if !starts_with_ignore_ascii_case(name, name_prefix) {
            continue;
        }
        let exact_case = name.starts_with(name_prefix);
        let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
        let raw_candidate = if is_dir {
            format!("{dir_prefix}{name}{preferred_sep}")
        } else {
            format!("{dir_prefix}{name}")
        };
        let insert_text = quote_path_if_needed(&raw_candidate);
        let label = if is_dir {
            format!("{name}{preferred_sep}")
        } else {
            name.to_string()
        };
        let item = CompletionItem {
            label,
            insert_text,
            replace_range: replace_range.clone(),
            kind: if is_dir {
                CompletionKind::Directory
            } else {
                CompletionKind::File
            },
            detail: Some(if is_dir { "目录" } else { "文件" }.to_string()),
            attachment: None,
        };
        if is_dir {
            dirs_found.push((exact_case, item));
        } else {
            files_found.push((exact_case, item));
        }
    }

    let sort_fn = |a: &(bool, CompletionItem), b: &(bool, CompletionItem)| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.label.to_ascii_lowercase().cmp(&b.1.label.to_ascii_lowercase()))
    };
    dirs_found.sort_by(sort_fn);
    files_found.sort_by(sort_fn);

    dirs_found
        .into_iter()
        .chain(files_found)
        .map(|(_, item)| item)
        .take(20)
        .collect()
}

fn quote_path_if_needed(path: &str) -> String {
    if path.contains([' ', '\t', '(', ')', '&', ';']) {
        format!("\"{path}\"")
    } else {
        path.to_string()
    }
}

fn starts_with_ignore_ascii_case(haystack: &str, prefix: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    let mut h = haystack.chars();
    for pc in prefix.chars() {
        let Some(hc) = h.next() else {
            return false;
        };
        if hc.to_lowercase().next() != pc.to_lowercase().next() {
            return false;
        }
    }
    true
}

fn cli_completions_for(cmd: &str, flags: bool) -> &'static [(&'static str, &'static str)] {
    let base = Path::new(cmd)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(cmd);
    if flags {
        return match base.to_ascii_lowercase().as_str() {
            "git" => &[
                ("--oneline", "简洁日志"),
                ("--cached", "暂存区差异"),
                ("--stat", "变更统计"),
                ("--amend", "修正上次提交"),
                ("--rebase", "变基拉取"),
                ("--hard", "重置工作区"),
                ("--all", "全部条目"),
                ("-m", "提交说明"),
            ],
            "cargo" => &[
                ("--workspace", "整个工作区"),
                ("--release", "发布构建"),
                ("--all-targets", "全部目标"),
                ("--nocapture", "显示测试输出"),
                ("-p", "指定 crate"),
                ("--test", "指定集成测试"),
            ],
            "npm" | "pnpm" | "yarn" => &[
                ("--save-dev", "开发依赖"),
                ("--global", "全局安装"),
                ("--frozen-lockfile", "锁定依赖"),
            ],
            "docker" => &[
                ("-it", "交互终端"),
                ("--rm", "退出自动删除"),
                ("-d", "后台运行"),
                ("-p", "端口映射"),
                ("-f", "实时日志/文件"),
            ],
            _ => &[("--help", "帮助信息"), ("--version", "查看版本")],
        };
    }

    match base.to_ascii_lowercase().as_str() {
        "git" => &[
            ("status", "工作区状态"),
            ("diff", "查看改动"),
            ("add", "暂存文件"),
            ("commit", "提交变更"),
            ("checkout", "切换分支/文件"),
            ("switch", "切换分支"),
            ("branch", "分支管理"),
            ("pull", "拉取远端"),
            ("push", "推送远端"),
            ("fetch", "获取远端引用"),
            ("log", "提交历史"),
            ("stash", "暂存改动"),
            ("rebase", "变基"),
            ("merge", "合并分支"),
            ("reset", "重置提交"),
            ("restore", "恢复文件"),
            ("worktree", "工作树管理"),
            ("cherry-pick", "拣选提交"),
        ],
        "cargo" => &[
            ("build", "编译项目"),
            ("check", "快速类型检查"),
            ("test", "运行测试"),
            ("run", "编译并运行"),
            ("clippy", "静态检查"),
            ("fmt", "代码格式化"),
            ("doc", "生成文档"),
            ("clean", "清理构建产物"),
            ("add", "添加依赖"),
            ("update", "更新依赖"),
            ("tree", "依赖树"),
            ("bench", "基准测试"),
        ],
        "npm" | "pnpm" | "yarn" => &[
            ("install", "安装依赖"),
            ("run", "运行脚本"),
            ("test", "运行测试"),
            ("dev", "启动开发服务"),
            ("build", "生产构建"),
            ("start", "启动应用"),
            ("ci", "干净安装"),
            ("audit", "安全审计"),
            ("update", "更新依赖"),
            ("exec", "执行包命令"),
        ],
        "docker" => &[
            ("ps", "查看容器"),
            ("images", "查看镜像"),
            ("run", "启动容器"),
            ("exec", "进入容器"),
            ("build", "构建镜像"),
            ("compose", "编排服务"),
            ("logs", "查看日志"),
            ("stop", "停止容器"),
            ("rm", "删除容器"),
            ("rmi", "删除镜像"),
            ("pull", "拉取镜像"),
            ("network", "网络管理"),
            ("volume", "数据卷管理"),
        ],
        "kubectl" => &[
            ("get", "列出资源"),
            ("describe", "资源详情"),
            ("logs", "容器日志"),
            ("apply", "应用配置"),
            ("delete", "删除资源"),
            ("exec", "执行命令"),
            ("port-forward", "端口转发"),
        ],
        "wmux" => &[
            ("list", "列出面板"),
            ("new-tab", "新建标签页"),
            ("split", "新建分屏"),
            ("focus", "聚焦面板"),
            ("send", "发送输入"),
            ("status", "查看状态"),
        ],
        _ => &[],
    }
}

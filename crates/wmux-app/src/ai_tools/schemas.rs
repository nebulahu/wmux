//! OpenAI-format JSON tool schemas for built-in, read-only, symbol search, and MCP discovery tools.

use serde_json::{Value, json};

/// Returns `true` iff `name` is one of the pure read-only inspection tools permitted in
/// `AiAgentMode::Diagnose`. Execution/write/process-control tools are physically excluded.
pub fn is_readonly_tool_name(name: &str) -> bool {
    matches!(
        name,
        "list_directory"
            | "read_file"
            | "search_files"
            | "search_symbols"
            | "search_mcp_tools"
            | "git_inspect"
            | "list_panes"
            | "list_blocks"
            | "capture_pane"
    )
}

/// Optional read-only Worktree symbol-index tool schema appended for `Plan` and `Execute` modes.
pub fn search_symbols_tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "search_symbols",
            "description": "在当前 Git Worktree 本地符号索引中按名称快速查找函数、结构体、枚举、类或接口定义（支持 Rust/TS/JS/Python/Go/C/Java）。只读安全操作。",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "符号名称或模糊片段，例如 `PaneBlockUiState` 或 `render_inline`。"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "最大返回条数（默认 20，上限 50）。"
                    }
                },
                "required": ["query"]
            }
        }
    })
}

/// Meta-tool schema for dynamic on-demand MCP tool discovery when > 15 MCP tools are registered.
pub fn search_mcp_tools_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "search_mcp_tools",
            "description": "按关键词检索已连接的外部 MCP 工具并将其 Schema 动态装载到当前回合，避免一次性加载过多工具浪费上下文。找到后即可在下一步直接调用对应 `mcp__...` 工具。",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "工具能力关键词，例如 `github issue`、`postgres query`、`linear`。"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "最多装载的工具数量（默认 6，上限 12）。"
                    }
                },
                "required": ["query"]
            }
        }
    })
}

/// Returns only the read-only subset of built-in tools for `AiAgentMode::Diagnose`.
/// Physically strips `run_command`, `edit_file`, `write_file`, `split_pane`, `stop_process`,
/// and `restart_block` so the model cannot launch commands during diagnosis/Q&A.
pub fn readonly_tool_definitions() -> Vec<Value> {
    builtin_tool_definitions()
        .into_iter()
        .filter(|def| {
            def.get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .is_some_and(is_readonly_tool_name)
        })
        .collect()
}

/// Returns the OpenAI Chat Completions `tools` JSON schema array for all built-in workspace tools.
pub fn builtin_tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "list_directory",
                "description": "列出指定目录下的子目录与文件（自动忽略 .git / target / node_modules 等缓存目录）。只读安全操作。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "目录路径（可为相对当前工作区的路径或绝对路径；留空默认当前工作区根目录）"
                        }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "按行区间只读查看文本文件内容（带行号输出，单次最多 200 行）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "要读取的文件路径"
                        },
                        "start_line": {
                            "type": "integer",
                            "description": "起始行号（从 1 开始，默认 1）"
                        },
                        "end_line": {
                            "type": "integer",
                            "description": "结束行号（包含该行，默认 160）"
                        }
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "search_files",
                "description": "在目录树中搜索包含指定文本关键字（不区分大小写）的文件与行号。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pattern": {
                            "type": "string",
                            "description": "要查找的关键字文本"
                        },
                        "path": {
                            "type": "string",
                            "description": "可选限定搜索的子目录或文件路径（默认当前工作区目录）"
                        }
                    },
                    "required": ["pattern"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "git_inspect",
                "description": "无锁只读查询当前工作区的 Git 分支、状态（git status --no-optional-locks）、.git/*.lock 锁文件与活跃 git 进程诊断、进行中的合并/变基状态、worktree 列表及近期代码变更摘要。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "include_diff": {
                            "type": "boolean",
                            "description": "是否附带未提交 diff 内容摘要（默认 true）"
                        }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "list_panes",
                "description": "列出当前工作区下所有终端分屏（Pane）的 ID、标题、Shell 类型、工作目录与运行状态。",
                "parameters": {
                    "type": "object",
                    "properties": {}
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "capture_pane",
                "description": "截取指定终端分屏最近的屏幕与滚动历史文本输出（用于查看报错栈或服务运行日志）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pane_id": {
                            "type": "string",
                            "description": "目标分屏 ID（可留空默认当前焦点分屏，支持 8 位短 ID 或完整 UUID）"
                        },
                        "lines": {
                            "type": "integer",
                            "description": "截取最近多少行（默认 80，最大 200）"
                        }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "split_pane",
                "description": "基于指定分屏向右（right）或向下（down）新建一个终端分屏，并返回新分屏的 pane_id（适合多服务分屏联调或目标分屏忙碌时新开终端）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pane_id": {
                            "type": "string",
                            "description": "基准分屏 ID（留空默认当前焦点分屏）"
                        },
                        "direction": {
                            "type": "string",
                            "enum": ["right", "down"],
                            "description": "分屏方向：right（向右水平拆分）或 down（向下垂直拆分）"
                        },
                        "cwd": {
                            "type": "string",
                            "description": "可选新分屏初始工作目录"
                        }
                    },
                    "required": ["direction"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "run_command",
                "description": "在当前工作区 Shell 中执行命令并捕获输出。单次命令（wait_mode=\"completion\"）默认通过无头直连子进程执行（target_mode=\"direct\"，不受终端分页器或提示符影响，返回精确退出码、stdout 与 stderr）；仅当需要作用于交互分屏或启动常驻服务（wait_mode=\"startup\"）时使用 target_mode=\"pane\"。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "适配当前 Shell 语法的可执行命令"
                        },
                        "pane_id": {
                            "type": "string",
                            "description": "可选目标分屏 ID；仅在 target_mode=\"pane\" 或 wait_mode=\"startup\" 时需要"
                        },
                        "target_mode": {
                            "type": "string",
                            "enum": ["direct", "pane"],
                            "description": "direct（单次完成命令默认，直接子进程执行、精准捕获退出码与输出）；pane（在交互式终端分屏中键入执行，适合常驻服务或交互上下文）"
                        },
                        "wait_mode": {
                            "type": "string",
                            "enum": ["completion", "startup"],
                            "description": "completion（默认，等待命令退出并返回退出码与输出，最长 30 秒）；startup（用于常驻服务启动，在终端分屏观察约 4 秒后截取启动日志立即返回）"
                        }
                    },
                    "required": ["command"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "edit_file",
                "description": "对已有 UTF-8 文本文件执行精确唯一片段替换（需用户 Diff 审批确认后落盘，自动保留原文件 CRLF/LF 与 BOM）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "目标文件路径"
                        },
                        "old_text": {
                            "type": "string",
                            "description": "文件中待替换的原始文本片段（须在文件内唯一匹配）"
                        },
                        "new_text": {
                            "type": "string",
                            "description": "替换后的新文本内容"
                        }
                    },
                    "required": ["path", "old_text", "new_text"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "list_blocks",
                "description": "查看指定分屏的 Warp 命令/进程块（Blocks）列表（含运行中进程 PID、监听端口、内存与历史块退出码/耗时），或传入 block_id 读取某一个块的完整输出。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pane_id": {
                            "type": "string",
                            "description": "可选目标分屏 ID（留空默认当前焦点分屏）"
                        },
                        "block_id": {
                            "type": "integer",
                            "description": "可选指定块 ID；传入时返回该块的详细输出"
                        },
                        "limit": {
                            "type": "integer",
                            "description": "返回最近多少个历史块摘要（默认 10，最大 30）"
                        }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "stop_process",
                "description": "停止指定分屏中正在运行的前台进程（需用户审批）。force=false 发送优雅 Ctrl+C；force=true 强杀该分屏下的业务子进程树并保留底层 Shell 存活。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pane_id": {
                            "type": "string",
                            "description": "目标分屏 ID（留空默认当前焦点分屏）"
                        },
                        "force": {
                            "type": "boolean",
                            "description": "是否强杀子进程树（默认 false 优雅停止）"
                        }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "restart_block",
                "description": "重启指定分屏中正在运行的进程，或重跑指定的历史命令块（需用户审批）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pane_id": {
                            "type": "string",
                            "description": "目标分屏 ID（留空默认当前焦点分屏）"
                        },
                        "block_id": {
                            "type": "integer",
                            "description": "可选指定要重跑的块 ID（留空默认重启当前活跃或最近一个块）"
                        }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "write_file",
                "description": "创建新 UTF-8 文本文件或完整覆写已有文本文件（需用户 Diff 审批确认后落盘，支持一键撤回）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "目标文件路径"
                        },
                        "content": {
                            "type": "string",
                            "description": "完整的文件文本内容"
                        }
                    },
                    "required": ["path", "content"]
                }
            }
        }),
    ]
}

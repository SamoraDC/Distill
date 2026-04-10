use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use clap::ValueEnum;
use serde::Serialize;
use serde_json::{json, Map, Value};

const LOCAL_SETTINGS_IGNORE: &str = ".claude/settings.local.json";
const LOCAL_NOTES_IGNORE: &str = ".claude/distill.generated.md";
const LEGACY_STATUSLINE_COMMAND: &str = "distill statusline || claude-pulse || echo distill";
const CURRENT_STATUSLINE_COMMAND: &str = "distill statusline";
const LEAN_SYSTEM_PROMPT: &str = "Token-efficient mode. Rules:\n\
1. Use Grep/Glob before Read — locate files before reading them.\n\
2. Read only the line range you need (use offset+limit) unless the file is under 100 lines.\n\
3. Do not restate the user request or summarize what you just did.\n\
4. Make parallel tool calls when independent — one message, multiple calls.\n\
5. Prefer Edit over Write for existing files.\n\
6. Do not add preamble or filler words. Lead with the action or answer.";

const IGNORED_REPO_DIRS: &[&str] = &[".git", "node_modules", "target"];

const BUILTIN_BASH_TRUNCATE_HOOK: &str = r#"#!/usr/bin/env bash
# distill built-in: lightweight bash output truncation
# Fallback for when RTK is not installed. Preserves stderr and errors.
# This hook caps long-output commands at 200 lines to reduce token waste.

if ! command -v jq >/dev/null 2>&1; then
  exit 0
fi

INPUT=$(cat)
CMD=$(echo "$INPUT" | jq -r '.tool_input.command // empty')

[ -z "$CMD" ] && exit 0

# Skip if already piped through head/tail/less/rtk/wc
echo "$CMD" | grep -qE '\|\s*(head|tail|less|rtk|wc)\b' && exit 0

# Detect commands that commonly produce long output
LONG_OUTPUT=false
case "$CMD" in
  find\ *|*\ find\ *) LONG_OUTPUT=true ;;
  cat\ *) LONG_OUTPUT=true ;;
  grep\ -r*|rg\ *|ag\ *) LONG_OUTPUT=true ;;
  git\ log*|git\ diff*) LONG_OUTPUT=true ;;
  npm\ *|yarn\ *|pnpm\ *) LONG_OUTPUT=true ;;
  cargo\ build*|cargo\ test*|cargo\ clippy*) LONG_OUTPUT=true ;;
  make\ *|cmake\ *) LONG_OUTPUT=true ;;
  docker\ *|kubectl\ *) LONG_OUTPUT=true ;;
  ls\ -l*|ls\ -a*|ls\ -R*) LONG_OUTPUT=true ;;
  pip\ *|python\ -m\ *) LONG_OUTPUT=true ;;
esac

if [ "$LONG_OUTPUT" = "true" ]; then
  TRUNCATED="${CMD} 2>&1 | head -200"
  ORIGINAL_INPUT=$(echo "$INPUT" | jq -c '.tool_input')
  UPDATED_INPUT=$(echo "$ORIGINAL_INPUT" | jq --arg cmd "$TRUNCATED" '.command = $cmd')
  jq -n --argjson updated "$UPDATED_INPUT" \
    '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow","permissionDecisionReason":"distill output cap (200 lines)","updatedInput":$updated}}'
fi
"#;

const DEFAULT_CLAUDEIGNORE: &str = "\
# distill generated — safe defaults to reduce accidental file reads\n\
# These patterns prevent Claude from reading irrelevant build artifacts,\n\
# dependencies, and generated files. Zero precision loss.\n\
node_modules/\n\
target/\n\
dist/\n\
build/\n\
.next/\n\
__pycache__/\n\
*.lock\n\
*.min.js\n\
*.min.css\n\
*.map\n\
coverage/\n\
.git/\n\
*.sqlite\n\
*.db\n\
";

pub const PLUGIN_MANIFEST: &str =
    include_str!("../plugins/distill-stack/.claude-plugin/plugin.json");
pub const MARKETPLACE_MANIFEST: &str = include_str!("../.claude-plugin/marketplace.json");

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum Scope {
    User,
    Project,
    Local,
}

impl Scope {
    fn settings_filename(self) -> &'static str {
        match self {
            Self::User | Self::Project => "settings.json",
            Self::Local => "settings.local.json",
        }
    }

    fn notes_label(self) -> &'static str {
        match self {
            Self::User => "User",
            Self::Project => "Project",
            Self::Local => "Local",
        }
    }
}

#[derive(Copy, Clone)]
struct ToolSpec {
    name: &'static str,
    command: Option<&'static str>,
    role: &'static str,
    conflict_class: Option<&'static str>,
    aliases: &'static [&'static str],
}

#[derive(Copy, Clone)]
enum ProbeBase {
    ProjectRoot,
    Home,
}

#[derive(Copy, Clone)]
enum ProbeKind {
    Installed,
    Configured,
}

#[derive(Copy, Clone)]
struct AdapterProbe {
    label: &'static str,
    base: ProbeBase,
    relative_path: &'static str,
    kind: ProbeKind,
}

#[derive(Copy, Clone)]
struct AdapterSpec {
    name: &'static str,
    layer: &'static str,
    role: &'static str,
    install_command: &'static str,
    official_source: &'static str,
    notes: &'static str,
    probes: &'static [AdapterProbe],
}

const TOOL_SPECS: [ToolSpec; 12] = [
    ToolSpec {
        name: "claude",
        command: Some("claude"),
        role: "Claude Code CLI",
        conflict_class: None,
        aliases: &["claude"],
    },
    ToolSpec {
        name: "grepai",
        command: Some("grepai"),
        role: "Semantic code retrieval",
        conflict_class: Some("semantic_search"),
        aliases: &["grepai", "grep ai"],
    },
    ToolSpec {
        name: "rtk",
        command: Some("rtk"),
        role: "Shell output compression",
        conflict_class: Some("shell_rewriter"),
        aliases: &["rtk"],
    },
    ToolSpec {
        name: "claude-pulse",
        command: Some("claude-pulse"),
        role: "Usage and status visibility",
        conflict_class: Some("statusline"),
        aliases: &["claude-pulse", "claude pulse"],
    },
    ToolSpec {
        name: "token-optimizer",
        command: Some("token-optimizer-mcp"),
        role: "Context audit and compaction support",
        conflict_class: Some("context_audit"),
        aliases: &["token-optimizer", "token optimizer", "token-optimizer-mcp"],
    },
    ToolSpec {
        name: "rolling-context",
        command: None,
        role: "Long-session compression proxy",
        conflict_class: Some("proxy"),
        aliases: &[
            "rolling-context",
            "rolling context",
            "claude-rolling-context",
        ],
    },
    ToolSpec {
        name: "snip",
        command: Some("snip"),
        role: "Alternative shell rewriter",
        conflict_class: Some("shell_rewriter"),
        aliases: &["snip"],
    },
    ToolSpec {
        name: "lean-ctx",
        command: Some("lean-ctx"),
        role: "AST-aware file and shell compression",
        conflict_class: Some("shell_rewriter"),
        aliases: &["lean-ctx", "lean ctx"],
    },
    ToolSpec {
        name: "graphify",
        command: Some("graphify"),
        role: "Codebase knowledge graph (5-71x token reduction)",
        conflict_class: Some("knowledge_graph"),
        aliases: &["graphify"],
    },
    ToolSpec {
        name: "code-review-graph",
        command: Some("code-review-graph"),
        role: "AST call graph for targeted reads (6.8-49x reduction)",
        conflict_class: Some("structural_graph"),
        aliases: &["code-review-graph", "code review graph"],
    },
    ToolSpec {
        name: "context-mode",
        command: None,
        role: "SQLite sandbox for tool output (98% context reduction)",
        conflict_class: Some("context_sandbox"),
        aliases: &["context-mode", "context mode"],
    },
    ToolSpec {
        name: "toonify",
        command: None,
        role: "Lossless TOON format compression for structured data",
        conflict_class: Some("data_compression"),
        aliases: &["toonify", "toonify-mcp"],
    },
];

const GREPAI_PROBES: [AdapterProbe; 2] = [
    AdapterProbe {
        label: "project:.grepairc.json",
        base: ProbeBase::ProjectRoot,
        relative_path: ".grepairc.json",
        kind: ProbeKind::Configured,
    },
    AdapterProbe {
        label: "project:grepai-config.json",
        base: ProbeBase::ProjectRoot,
        relative_path: "grepai-config.json",
        kind: ProbeKind::Configured,
    },
];

const RTK_PROBES: [AdapterProbe; 2] = [
    AdapterProbe {
        label: "home:.config/rtk/config.toml",
        base: ProbeBase::Home,
        relative_path: ".config/rtk/config.toml",
        kind: ProbeKind::Configured,
    },
    AdapterProbe {
        label: "home:.claude/RTK.md",
        base: ProbeBase::Home,
        relative_path: ".claude/RTK.md",
        kind: ProbeKind::Installed,
    },
];

const ROLLING_CONTEXT_PROBES: [AdapterProbe; 2] = [
    AdapterProbe {
        label: "home:.claude/plugins/cache/rolling-context-marketplace",
        base: ProbeBase::Home,
        relative_path: ".claude/plugins/cache/rolling-context-marketplace",
        kind: ProbeKind::Installed,
    },
    AdapterProbe {
        label: "home:.claude/plugins/cache/rolling-context",
        base: ProbeBase::Home,
        relative_path: ".claude/plugins/cache/rolling-context",
        kind: ProbeKind::Installed,
    },
];

const TOKEN_OPTIMIZER_PROBES: [AdapterProbe; 2] = [
    AdapterProbe {
        label: "home:.token-optimizer",
        base: ProbeBase::Home,
        relative_path: ".token-optimizer",
        kind: ProbeKind::Installed,
    },
    AdapterProbe {
        label: "home:.claude-global/hooks",
        base: ProbeBase::Home,
        relative_path: ".claude-global/hooks",
        kind: ProbeKind::Configured,
    },
];

const CLAUDE_PULSE_PROBES: [AdapterProbe; 1] = [AdapterProbe {
    label: "home:.claude-pulse",
    base: ProbeBase::Home,
    relative_path: ".claude-pulse",
    kind: ProbeKind::Installed,
}];

const GRAPHIFY_PROBES: [AdapterProbe; 2] = [
    AdapterProbe {
        label: "project:graphify-out",
        base: ProbeBase::ProjectRoot,
        relative_path: "graphify-out",
        kind: ProbeKind::Configured,
    },
    AdapterProbe {
        label: "project:.graphifyignore",
        base: ProbeBase::ProjectRoot,
        relative_path: ".graphifyignore",
        kind: ProbeKind::Configured,
    },
];

const CODE_REVIEW_GRAPH_PROBES: [AdapterProbe; 1] = [AdapterProbe {
    label: "project:.code-review-graph",
    base: ProbeBase::ProjectRoot,
    relative_path: ".code-review-graph",
    kind: ProbeKind::Installed,
}];

const ADAPTER_SPECS: [AdapterSpec; 9] = [
    AdapterSpec {
        name: "grepai",
        layer: "retrieval",
        role: "Semantic code retrieval",
        install_command: "bun add -g @grepai/cli",
        official_source: "https://github.com/bismuth1991/grepai-ts",
        notes: "Use GrepAI to reduce broad repo reads before asking Claude to open large files.",
        probes: &GREPAI_PROBES,
    },
    AdapterSpec {
        name: "rtk",
        layer: "shell_compression",
        role: "Shell output compression",
        install_command: "cargo install --git https://github.com/rtk-ai/rtk",
        official_source: "https://github.com/rtk-ai/rtk",
        notes: "RTK should be the single owner of Bash PreToolUse rewriting when enabled.",
        probes: &RTK_PROBES,
    },
    AdapterSpec {
        name: "rolling-context",
        layer: "long_session",
        role: "Long-session compression proxy",
        install_command: "/plugin marketplace add https://github.com/NodeNestor/nestor-plugins && /plugin install rolling-context",
        official_source: "https://github.com/NodeNestor/claude-rolling-context",
        notes: "Rolling Context is best reserved for long Claude sessions where compaction starts dropping useful history.",
        probes: &ROLLING_CONTEXT_PROBES,
    },
    AdapterSpec {
        name: "token-optimizer",
        layer: "context_audit",
        role: "Context audit and compaction support",
        install_command: "npm install -g @ooples/token-optimizer-mcp",
        official_source: "https://github.com/ooples/token-optimizer-mcp",
        notes: "Token Optimizer helps surface hidden overhead and compaction survival issues without taking over shell rewriting.",
        probes: &TOKEN_OPTIMIZER_PROBES,
    },
    AdapterSpec {
        name: "claude-pulse",
        layer: "status_visibility",
        role: "Usage analytics and visibility",
        install_command: "npm install -g claude-pulse",
        official_source: "https://github.com/ayumu436/claude-pulse",
        notes: "claude-pulse is for analytics and sync, while `distill statusline` remains the built-in local status renderer.",
        probes: &CLAUDE_PULSE_PROBES,
    },
    AdapterSpec {
        name: "graphify",
        layer: "knowledge_graph",
        role: "Codebase knowledge graph (5-71.5x token reduction per query, zero precision loss)",
        install_command: "pip install graphifyy && graphify install",
        official_source: "https://github.com/safishamsi/graphify",
        notes: "Graphify builds a persistent knowledge graph from code, docs, and images via tree-sitter AST. Queries the graph instead of re-reading files. Best for repos with 20+ files. Complements GrepAI (text search) with structural understanding.",
        probes: &GRAPHIFY_PROBES,
    },
    AdapterSpec {
        name: "code-review-graph",
        layer: "structural_graph",
        role: "AST call graph for targeted reads (6.8-49x reduction, zero precision loss)",
        install_command: "Install as MCP server — see https://github.com/tirth8205/code-review-graph",
        official_source: "https://github.com/tirth8205/code-review-graph",
        notes: "Builds a tree-sitter call graph in SQLite. Computes blast radius for changes so Claude reads only affected files and their tests. Ideal for code reviews and refactoring in large repos.",
        probes: &CODE_REVIEW_GRAPH_PROBES,
    },
    AdapterSpec {
        name: "context-mode",
        layer: "context_sandbox",
        role: "SQLite sandbox for tool output (98% context reduction, architecturally lossless)",
        install_command: "Install as Claude Code plugin — see https://github.com/mksglu/context-mode",
        official_source: "https://github.com/mksglu/context-mode",
        notes: "Intercepts tool output and stores raw data in SQLite FTS5 instead of the context window. Only summaries enter context. Data is never lost, just deferred. Sessions extend from ~30 min to 3+ hours.",
        probes: &[],
    },
    AdapterSpec {
        name: "toonify",
        layer: "data_compression",
        role: "Lossless TOON format compression for structured data (30-60% reduction)",
        install_command: "Install as MCP plugin — see https://github.com/PCIRCLE-AI/toonify-mcp",
        official_source: "https://github.com/PCIRCLE-AI/toonify-mcp",
        notes: "PostToolUse hook that converts JSON/CSV/YAML to TOON format. Deterministic lossless round-trip. Benchmarked at +4pp accuracy vs JSON while using 40% fewer tokens.",
        probes: &[],
    },
];

#[derive(Debug, Serialize)]
pub struct ToolStatus {
    name: &'static str,
    found: bool,
    path: Option<String>,
    role: &'static str,
    conflict_class: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct ConfigFileStatus {
    label: String,
    path: String,
    exists: bool,
}

#[derive(Debug, Serialize)]
pub struct ConfiguredTool {
    name: String,
    conflict_class: Option<&'static str>,
    locations: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct AdapterStatus {
    name: &'static str,
    layer: &'static str,
    role: &'static str,
    installed: bool,
    binary_path: Option<String>,
    install_evidence: Vec<String>,
    configured: bool,
    config_evidence: Vec<String>,
    install_command: &'static str,
    official_source: &'static str,
    notes: &'static str,
}

#[derive(Debug, Serialize)]
pub struct RepoStats {
    file_count: usize,
    large_repo_hint: bool,
}

#[derive(Debug, Serialize)]
pub struct ClaudeMdStats {
    path: String,
    exists: bool,
    estimated_tokens: usize,
    warning: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct McpOverhead {
    path: String,
    server_count: usize,
    estimated_tokens_per_request: usize,
    warning: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SavingsEntry {
    technique: String,
    status: String,
    category: String,
    estimated_saving: String,
    precision_effect: String,
}

#[derive(Debug, Serialize)]
pub struct LayerRecommendation {
    layer: String,
    selection: String,
    reason: String,
}

#[derive(Debug, Serialize)]
pub struct DoctorReport {
    cwd: String,
    project_root: String,
    os: String,
    arch: String,
    shell: Option<String>,
    is_git_repo: bool,
    repo_stats: RepoStats,
    claude_config_target: String,
    config_files: Vec<ConfigFileStatus>,
    tools: Vec<ToolStatus>,
    configured_tools: Vec<ConfiguredTool>,
    adapters: Vec<AdapterStatus>,
    recommended_stack: Vec<LayerRecommendation>,
    claudemd_stats: Option<ClaudeMdStats>,
    mcp_overhead: Option<McpOverhead>,
    savings_estimate: Vec<SavingsEntry>,
    warnings: Vec<String>,
    recommendations: Vec<String>,
}

#[derive(Debug)]
pub struct InitReport {
    pub target: PathBuf,
    pub notes_path: PathBuf,
    pub backup_path: Option<PathBuf>,
    pub gitignore_path: Option<PathBuf>,
    pub claudeignore_path: Option<PathBuf>,
    pub bash_hook_path: Option<PathBuf>,
    pub applied_notes: Vec<String>,
    pub next_steps: Vec<String>,
}

struct CandidateFile {
    label: &'static str,
    path: PathBuf,
    scan_for_tool_refs: bool,
}

fn generate_claudeignore(project_root: &Path) -> Result<Option<PathBuf>> {
    let path = project_root.join(".claudeignore");
    if path.exists() {
        return Ok(None);
    }
    fs::write(&path, DEFAULT_CLAUDEIGNORE)
        .with_context(|| format!("Failed writing {}", path.display()))?;
    Ok(Some(path))
}

fn generate_builtin_bash_hook(project_root: &Path) -> Result<Option<PathBuf>> {
    let hooks_dir = project_root.join(".claude").join("hooks");
    fs::create_dir_all(&hooks_dir)
        .with_context(|| format!("Failed creating {}", hooks_dir.display()))?;

    let hook_path = hooks_dir.join("distill-bash-cap.sh");
    fs::write(
        &hook_path,
        BUILTIN_BASH_TRUNCATE_HOOK,
    )
    .with_context(|| format!("Failed writing {}", hook_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&hook_path)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&hook_path, perms)?;
    }

    Ok(Some(hook_path))
}

fn estimate_tokens(text: &str) -> usize {
    // Heuristic: ~4 characters per token for English/code
    text.len().div_ceil(4)
}

pub fn doctor() -> Result<DoctorReport> {
    let cwd = env::current_dir().context("Could not determine current directory")?;
    let project_root = project_root_from(&cwd);
    let home = home_dir();
    let config_candidates = candidate_config_files(&project_root, home.as_deref());
    let config_files = config_candidates
        .iter()
        .map(|candidate| ConfigFileStatus {
            label: candidate.label.to_string(),
            path: candidate.path.display().to_string(),
            exists: candidate.path.exists(),
        })
        .collect::<Vec<_>>();
    let tools = detect_tools();
    let repo_stats = scan_repo_stats(&project_root)?;
    let mut warnings = Vec::new();
    let configured_tools = configured_tools(&config_candidates, &mut warnings)?;
    let adapters = adapter_statuses(&project_root, home.as_deref(), &tools, &configured_tools);
    let recommendations = build_recommendations(&adapters, &repo_stats);
    let recommended_stack = build_stack_plan(&tools, &adapters, &repo_stats);

    let installed_shell_rewriters = tools
        .iter()
        .filter(|tool| tool.found && tool.conflict_class == Some("shell_rewriter"))
        .map(|tool| tool.name)
        .collect::<Vec<_>>();
    if installed_shell_rewriters.len() > 1 {
        warnings.push(format!(
            "Multiple shell rewriters detected in PATH: {}. Keep only one owner for Bash PreToolUse rewriting.",
            installed_shell_rewriters.join(", ")
        ));
    }

    let configured_shell_rewriters = configured_tools
        .iter()
        .filter(|tool| tool.conflict_class == Some("shell_rewriter"))
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    if configured_shell_rewriters.len() > 1 {
        warnings.push(format!(
            "Multiple shell rewriters are referenced in Claude settings/MCP config: {}. Clean up stale hooks before relying on token savings.",
            configured_shell_rewriters.join(", ")
        ));
    }

    if !tools.iter().any(|tool| tool.name == "claude" && tool.found) {
        warnings.push(
            "Claude Code CLI was not found in PATH. `distill` can still render config, but it cannot validate the full local stack yet."
                .into(),
        );
    }

    let project_local_settings = project_root.join(".claude").join("settings.local.json");
    if project_local_settings.exists()
        && find_git_root(&project_root).is_some()
        && !gitignore_contains_entries(&project_root.join(".gitignore"), &[LOCAL_SETTINGS_IGNORE])
    {
        warnings.push(
            "`.claude/settings.local.json` exists but is not ignored by the repository `.gitignore`. That can leak local Claude Code preferences into source control."
                .into(),
        );
    }

    for configured in &configured_tools {
        if configured.name == "claude" {
            continue;
        }

        if let Some(adapter) = adapters
            .iter()
            .find(|adapter| adapter.name == configured.name)
        {
            if !adapter.installed {
                warnings.push(format!(
                    "`{}` is referenced in configuration ({}) but no local install/runtime evidence was found yet.",
                    configured.name,
                    configured.locations.join(", ")
                ));
            }
        } else if !tools
            .iter()
            .any(|tool| tool.name == configured.name && tool.found)
        {
            warnings.push(format!(
                "`{}` is referenced in configuration ({}) but is not available in PATH.",
                configured.name,
                configured.locations.join(", ")
            ));
        }
    }

    // CLAUDE.md audit
    let claudemd_path = project_root.join("CLAUDE.md");
    let claudemd_stats = if claudemd_path.exists() {
        let content = fs::read_to_string(&claudemd_path).unwrap_or_default();
        let tokens = estimate_tokens(&content);
        let warning = if tokens > 2000 {
            Some(format!(
                "CLAUDE.md is ~{tokens} tokens. Keep under 2000 to minimize per-request overhead. Move detailed instructions to skills or docs/ files."
            ))
        } else {
            None
        };
        if let Some(ref w) = warning {
            warnings.push(w.clone());
        }
        Some(ClaudeMdStats {
            path: claudemd_path.display().to_string(),
            exists: true,
            estimated_tokens: tokens,
            warning,
        })
    } else {
        Some(ClaudeMdStats {
            path: claudemd_path.display().to_string(),
            exists: false,
            estimated_tokens: 0,
            warning: None,
        })
    };

    // MCP overhead audit
    let mcp_path = project_root.join(".mcp.json");
    let mcp_overhead = if mcp_path.exists() {
        let content = fs::read_to_string(&mcp_path).unwrap_or_default();
        let server_count = content.matches("\"command\"").count()
            + content.matches("\"url\"").count();
        let estimated_overhead = server_count * 1500;
        let warning = if estimated_overhead > 10_000 {
            Some(format!(
                "~{server_count} MCP servers detected (~{estimated_overhead} tokens overhead per request). Disable unused servers with `/mcp`."
            ))
        } else {
            None
        };
        if let Some(ref w) = warning {
            warnings.push(w.clone());
        }
        Some(McpOverhead {
            path: mcp_path.display().to_string(),
            server_count,
            estimated_tokens_per_request: estimated_overhead,
            warning,
        })
    } else {
        None
    };

    // Savings estimate
    let savings_estimate = build_savings_estimate(&adapters, &project_root);

    Ok(DoctorReport {
        cwd: cwd.display().to_string(),
        project_root: project_root.display().to_string(),
        os: env::consts::OS.to_string(),
        arch: env::consts::ARCH.to_string(),
        shell: current_shell(),
        is_git_repo: find_git_root(&project_root).is_some(),
        repo_stats,
        claude_config_target: settings_path_from(Scope::Local, &project_root, home.as_deref())?
            .display()
            .to_string(),
        config_files,
        tools,
        configured_tools,
        adapters,
        recommended_stack,
        claudemd_stats,
        mcp_overhead,
        savings_estimate,
        warnings,
        recommendations,
    })
}

pub fn init(scope: Scope, force: bool) -> Result<InitReport> {
    let cwd = env::current_dir().context("Could not determine current directory")?;
    let project_root = project_root_from(&cwd);
    let home = home_dir();
    let target = settings_path_from(scope, &project_root, home.as_deref())?;
    let parent = target
        .parent()
        .context("Could not compute parent directory for settings target")?;
    fs::create_dir_all(parent).with_context(|| format!("Failed to create {}", parent.display()))?;

    let rtk_installed = which_like("rtk").is_some();
    let generated = generated_settings_object(rtk_installed, &project_root);
    let mut applied_notes = Vec::new();
    let mut backup_path = None;

    let final_settings = if target.exists() {
        if !force {
            anyhow::bail!(
                "Refusing to overwrite existing settings at {}. Re-run with --force after reviewing the file.",
                target.display()
            );
        }

        let backup = backup_existing_file(&target)?;
        applied_notes.push(format!(
            "Backed up the previous settings file to `{}` before applying changes.",
            backup.display()
        ));
        backup_path = Some(backup);

        match read_json_object(&target) {
            Ok(Some(existing)) => {
                let (merged, merge_notes) = merge_settings(existing, &generated);
                applied_notes.extend(merge_notes);
                Value::Object(merged)
            }
            Ok(None) => {
                applied_notes.push(
                    "Existing settings file was empty, so a fresh distill baseline was written."
                        .into(),
                );
                Value::Object(generated)
            }
            Err(error) => {
                applied_notes.push(format!(
                    "Existing settings were not valid JSON ({error}). Replaced them with a clean distill baseline after backup."
                ));
                Value::Object(generated)
            }
        }
    } else {
        applied_notes.push("Created a new Claude Code settings file.".into());
        Value::Object(generated)
    };

    write_pretty_json(&target, &final_settings)?;

    let gitignore_path = if scope == Scope::Local {
        let git_root = find_git_root(&project_root);
        if let Some(root) = git_root {
            let gitignore = root.join(".gitignore");
            if ensure_gitignore_entries(&gitignore, &[LOCAL_SETTINGS_IGNORE, LOCAL_NOTES_IGNORE])? {
                applied_notes.push(format!(
                    "Updated `{}` so local Claude artifacts stay out of source control.",
                    gitignore.display()
                ));
            } else {
                applied_notes.push(format!(
                    "`{}` already ignored local Claude artifacts.",
                    gitignore.display()
                ));
            }
            Some(gitignore)
        } else {
            applied_notes.push(
                "No Git repository was detected, so `.gitignore` was not updated for local artifacts."
                    .into(),
            );
            None
        }
    } else {
        None
    };

    let claudeignore_path = match generate_claudeignore(&project_root) {
        Ok(Some(path)) => {
            applied_notes.push(format!(
                "Created `.claudeignore` at `{}` with safe defaults to prevent reading irrelevant files (zero precision loss).",
                path.display()
            ));
            Some(path)
        }
        Ok(None) => {
            applied_notes.push(
                "`.claudeignore` already exists — preserved the existing file.".into(),
            );
            None
        }
        Err(error) => {
            applied_notes.push(format!(
                "Could not create `.claudeignore`: {error}. You can create it manually."
            ));
            None
        }
    };

    let bash_hook_path = if !rtk_installed {
        match generate_builtin_bash_hook(&project_root) {
            Ok(Some(path)) => {
                applied_notes.push(format!(
                    "Created built-in Bash output cap hook at `{}` (RTK not detected). Caps long commands at 200 lines while preserving stderr and errors.",
                    path.display()
                ));
                Some(path)
            }
            Ok(None) => None,
            Err(error) => {
                applied_notes.push(format!(
                    "Could not create built-in Bash hook: {error}."
                ));
                None
            }
        }
    } else {
        applied_notes
            .push("RTK detected — skipped built-in Bash hook to avoid shell_rewriter conflict.".into());
        None
    };

    let notes_path = parent.join("distill.generated.md");
    fs::write(
        &notes_path,
        render_notes(scope, &applied_notes, backup_path.as_deref()),
    )
    .with_context(|| format!("Failed writing {}", notes_path.display()))?;

    Ok(InitReport {
        target,
        notes_path,
        backup_path,
        gitignore_path,
        claudeignore_path,
        bash_hook_path,
        applied_notes,
        next_steps: vec![
            "Run `distill doctor` to validate the active stack and catch hook overlap.".into(),
            "Install only one Bash shell rewriter at a time, with RTK as the preferred owner.".into(),
            "Use the generated notes file to install GrepAI, Graphify, Rolling Context, and other recommended tools.".into(),
            "Run Claude through `distill run -- ...` after the stack is in place so the lean profile stays reproducible.".into(),
        ],
    })
}

#[derive(Debug, Serialize)]
pub struct AuditReport {
    claudemd: Option<ClaudeMdStats>,
    mcp: Option<McpOverhead>,
    claudeignore_exists: bool,
    claudeignore_pattern_count: usize,
    shell_compression: String,
    semantic_search: String,
    knowledge_graph: String,
    structural_graph: String,
    context_sandbox: String,
    data_compression: String,
    long_session: String,
    savings_estimate: Vec<SavingsEntry>,
    recommendations: Vec<AuditRecommendation>,
}

#[derive(Debug, Serialize)]
pub struct AuditRecommendation {
    priority: u8,
    technique: String,
    saving: String,
    precision_effect: String,
    action: String,
}

pub fn audit() -> Result<AuditReport> {
    let cwd = env::current_dir().context("Could not determine current directory")?;
    let project_root = project_root_from(&cwd);
    let home = home_dir();
    let tools = detect_tools();
    let config_candidates = candidate_config_files(&project_root, home.as_deref());
    let mut warnings = Vec::new();
    let configured_tools = configured_tools(&config_candidates, &mut warnings)?;
    let adapters = adapter_statuses(&project_root, home.as_deref(), &tools, &configured_tools);

    let claudemd_path = project_root.join("CLAUDE.md");
    let claudemd = if claudemd_path.exists() {
        let content = fs::read_to_string(&claudemd_path).unwrap_or_default();
        let tokens = estimate_tokens(&content);
        Some(ClaudeMdStats {
            path: claudemd_path.display().to_string(),
            exists: true,
            estimated_tokens: tokens,
            warning: if tokens > 2000 {
                Some(format!("~{tokens} tokens. Move detailed instructions to skills or docs/."))
            } else {
                None
            },
        })
    } else {
        Some(ClaudeMdStats {
            path: claudemd_path.display().to_string(),
            exists: false,
            estimated_tokens: 0,
            warning: None,
        })
    };

    let mcp_path = project_root.join(".mcp.json");
    let mcp = if mcp_path.exists() {
        let content = fs::read_to_string(&mcp_path).unwrap_or_default();
        let server_count = content.matches("\"command\"").count() + content.matches("\"url\"").count();
        Some(McpOverhead {
            path: mcp_path.display().to_string(),
            server_count,
            estimated_tokens_per_request: server_count * 1500,
            warning: if server_count > 6 { Some("Consider disabling unused MCP servers.".into()) } else { None },
        })
    } else {
        None
    };

    let claudeignore_path = project_root.join(".claudeignore");
    let claudeignore_exists = claudeignore_path.exists();
    let claudeignore_pattern_count = if claudeignore_exists {
        fs::read_to_string(&claudeignore_path)
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
            .count()
    } else {
        0
    };

    let layer_status = |name: &str| -> String {
        if adapter_is_ready(&adapters, name) {
            name.into()
        } else {
            "none".into()
        }
    };

    let shell_compression = if adapter_is_ready(&adapters, "rtk") {
        "rtk".into()
    } else if adapter_is_ready(&adapters, "snip") {
        "snip".into()
    } else if adapter_is_ready(&adapters, "lean-ctx") {
        "lean-ctx".into()
    } else if project_root.join(".claude/hooks/distill-bash-cap.sh").exists() {
        "distill-builtin".into()
    } else {
        "none".into()
    };

    let semantic_search = match (
        adapter_is_ready(&adapters, "grepai"),
        adapter_is_ready(&adapters, "graphify"),
    ) {
        (true, true) => "grepai + graphify",
        (true, false) => "grepai",
        (false, true) => "graphify",
        (false, false) => "none",
    }
    .into();

    let savings_estimate = build_savings_estimate(&adapters, &project_root);

    let mut recommendations = Vec::new();

    if !claudeignore_exists {
        recommendations.push(AuditRecommendation {
            priority: 1,
            technique: ".claudeignore".into(),
            saving: "30-40% startup tokens".into(),
            precision_effect: "improves (removes noise)".into(),
            action: "Run `distill init` to generate one, or create manually.".into(),
        });
    }

    if shell_compression == "none" {
        recommendations.push(AuditRecommendation {
            priority: 1,
            technique: "Shell compression (RTK)".into(),
            saving: "60-90% shell output".into(),
            precision_effect: "neutral (errors preserved)".into(),
            action: "cargo install --git https://github.com/rtk-ai/rtk".into(),
        });
    }

    if !adapter_is_ready(&adapters, "grepai") {
        recommendations.push(AuditRecommendation {
            priority: 2,
            technique: "GrepAI semantic search".into(),
            saving: "97% input tokens on search".into(),
            precision_effect: "improves (+12.5% accuracy)".into(),
            action: "bun add -g @grepai/cli".into(),
        });
    }

    if !adapter_is_ready(&adapters, "graphify") {
        recommendations.push(AuditRecommendation {
            priority: 2,
            technique: "Graphify knowledge graph".into(),
            saving: "5-71.5x per query".into(),
            precision_effect: "improves (recall 1.0)".into(),
            action: "pip install graphifyy && graphify install".into(),
        });
    }

    if !adapter_is_ready(&adapters, "code-review-graph") {
        recommendations.push(AuditRecommendation {
            priority: 3,
            technique: "code-review-graph".into(),
            saving: "6.8-49x on reviews".into(),
            precision_effect: "neutral (100% affected code)".into(),
            action: "Install as MCP server — see https://github.com/tirth8205/code-review-graph".into(),
        });
    }

    if !adapter_is_ready(&adapters, "toonify") {
        recommendations.push(AuditRecommendation {
            priority: 3,
            technique: "Toonify TOON format".into(),
            saving: "30-60% on structured data".into(),
            precision_effect: "improves (+4pp accuracy)".into(),
            action: "Install as MCP plugin — see https://github.com/PCIRCLE-AI/toonify-mcp".into(),
        });
    }

    if !adapter_is_ready(&adapters, "context-mode") {
        recommendations.push(AuditRecommendation {
            priority: 3,
            technique: "Context-Mode sandbox".into(),
            saving: "98% tool output".into(),
            precision_effect: "neutral (data in SQLite)".into(),
            action: "Install as plugin — see https://github.com/mksglu/context-mode".into(),
        });
    }

    Ok(AuditReport {
        claudemd,
        mcp,
        claudeignore_exists,
        claudeignore_pattern_count,
        shell_compression,
        semantic_search,
        knowledge_graph: layer_status("graphify"),
        structural_graph: layer_status("code-review-graph"),
        context_sandbox: layer_status("context-mode"),
        data_compression: layer_status("toonify"),
        long_session: layer_status("rolling-context"),
        savings_estimate,
        recommendations,
    })
}

pub fn plugin_manifest() -> &'static str {
    PLUGIN_MANIFEST
}

pub fn marketplace_manifest() -> &'static str {
    MARKETPLACE_MANIFEST
}

pub fn statusline() -> String {
    let cwd = env::current_dir().ok();
    let home = home_dir();
    let project_root = cwd
        .as_deref()
        .map(project_root_from)
        .unwrap_or_else(|| PathBuf::from("."));
    let tools = detect_tools();
    let mut warnings = Vec::new();
    let configured_tools = configured_tools(
        &candidate_config_files(&project_root, home.as_deref()),
        &mut warnings,
    )
    .unwrap_or_default();
    let adapters = adapter_statuses(&project_root, home.as_deref(), &tools, &configured_tools);
    let adapter_map = adapters
        .into_iter()
        .map(|adapter| (adapter.name, adapter.installed || adapter.configured))
        .collect::<BTreeMap<_, _>>();
    format!(
        "distill | g{} r{} rc{} to{} cp{}",
        indicator(adapter_map.get("grepai").copied().unwrap_or(false)),
        indicator(adapter_map.get("rtk").copied().unwrap_or(false)),
        indicator(adapter_map.get("rolling-context").copied().unwrap_or(false)),
        indicator(adapter_map.get("token-optimizer").copied().unwrap_or(false)),
        indicator(adapter_map.get("claude-pulse").copied().unwrap_or(false)),
    )
}

pub fn run_claude(args: &[String]) -> Result<i32> {
    let cwd = env::current_dir().context("Could not determine current directory")?;
    let project_root = project_root_from(&cwd);
    let claude_path = which_like("claude").context("Claude CLI was not found in PATH")?;

    let mut command = Command::new(claude_path);
    command.env("DISTILL_ENABLED", "1");
    command.env("DISTILL_PROJECT_ROOT", &project_root);
    for arg in assemble_lean_claude_args(args, &project_root) {
        command.arg(arg);
    }

    let status = command
        .status()
        .context("Failed to launch Claude CLI through distill lean mode")?;
    Ok(status.code().unwrap_or(1))
}

fn indicator(enabled: bool) -> char {
    if enabled {
        '+'
    } else {
        '-'
    }
}

fn detect_tools() -> Vec<ToolStatus> {
    TOOL_SPECS
        .iter()
        .map(|spec| {
            let path = spec.command.and_then(which_like);
            ToolStatus {
                name: spec.name,
                found: path.is_some(),
                path,
                role: spec.role,
                conflict_class: spec.conflict_class,
            }
        })
        .collect()
}

fn assemble_lean_claude_args(args: &[String], project_root: &Path) -> Vec<String> {
    let mut final_args = Vec::new();

    if !has_flag(args, "--disable-slash-commands") {
        final_args.push("--disable-slash-commands".into());
    }
    if !has_flag(args, "--strict-mcp-config") {
        final_args.push("--strict-mcp-config".into());
    }
    if !has_flag(args, "--setting-sources") {
        final_args.push("--setting-sources".into());
        final_args.push("local".into());
    }
    if !has_flag(args, "--add-dir") {
        final_args.push("--add-dir".into());
        final_args.push(project_root.display().to_string());
    }
    if !has_any_flag(
        args,
        &[
            "--system-prompt",
            "--system-prompt-file",
            "--append-system-prompt",
            "--append-system-prompt-file",
        ],
    ) {
        final_args.push("--append-system-prompt".into());
        final_args.push(LEAN_SYSTEM_PROMPT.into());
    }

    final_args.extend(args.iter().cloned());
    final_args
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|arg| arg == flag)
}

fn has_any_flag(args: &[String], flags: &[&str]) -> bool {
    flags.iter().any(|flag| has_flag(args, flag))
}

fn adapter_statuses(
    project_root: &Path,
    home: Option<&Path>,
    tools: &[ToolStatus],
    configured_tools: &[ConfiguredTool],
) -> Vec<AdapterStatus> {
    let tool_map = tools
        .iter()
        .map(|tool| (tool.name, tool))
        .collect::<BTreeMap<_, _>>();
    let configured_map = configured_tools
        .iter()
        .map(|tool| (tool.name.as_str(), tool.locations.clone()))
        .collect::<BTreeMap<_, _>>();

    ADAPTER_SPECS
        .iter()
        .map(|spec| {
            let binary_path = tool_map
                .get(spec.name)
                .and_then(|tool| tool.path.as_ref().cloned());
            let mut install_evidence = Vec::new();
            let mut config_evidence = configured_map.get(spec.name).cloned().unwrap_or_default();

            for probe in spec.probes {
                let Some(path) = probe_path(*probe, project_root, home) else {
                    continue;
                };
                if !path.exists() {
                    continue;
                }

                let evidence = format!("{} ({})", probe.label, path.display());
                match probe.kind {
                    ProbeKind::Installed => install_evidence.push(evidence),
                    ProbeKind::Configured => config_evidence.push(evidence),
                }
            }

            config_evidence.sort();
            config_evidence.dedup();
            install_evidence.sort();
            install_evidence.dedup();

            AdapterStatus {
                name: spec.name,
                layer: spec.layer,
                role: spec.role,
                installed: binary_path.is_some() || !install_evidence.is_empty(),
                binary_path,
                install_evidence,
                configured: !config_evidence.is_empty(),
                config_evidence,
                install_command: spec.install_command,
                official_source: spec.official_source,
                notes: spec.notes,
            }
        })
        .collect()
}

fn probe_path(probe: AdapterProbe, project_root: &Path, home: Option<&Path>) -> Option<PathBuf> {
    match probe.base {
        ProbeBase::ProjectRoot => Some(project_root.join(probe.relative_path)),
        ProbeBase::Home => home.map(|home| home.join(probe.relative_path)),
    }
}

fn adapter_is_ready(adapters: &[AdapterStatus], name: &str) -> bool {
    adapters
        .iter()
        .find(|adapter| adapter.name == name)
        .map(|adapter| adapter.installed || adapter.configured)
        .unwrap_or(false)
}

fn build_recommendations(adapters: &[AdapterStatus], repo_stats: &RepoStats) -> Vec<String> {
    let mut recommendations = Vec::new();

    // Priority 1 — Critical (highest impact, zero precision loss)
    if !adapter_is_ready(adapters, "rtk") {
        recommendations.push(
            "[P1] Install RTK for 60-90% shell output reduction (preserves errors). Keep it as the only Bash PreToolUse rewriter."
                .into(),
        );
    }

    if !adapter_is_ready(adapters, "grepai") {
        if repo_stats.large_repo_hint {
            recommendations.push(
                "[P1] This is a large repository. GrepAI provides 97% input token reduction on searches with +12.5% accuracy improvement."
                    .into(),
            );
        } else {
            recommendations.push(
                "[P2] Install GrepAI for semantic code search when exploration starts dominating cost."
                    .into(),
            );
        }
    }

    // Priority 2 — High (large savings, improves precision)
    if !adapter_is_ready(adapters, "graphify") {
        if repo_stats.large_repo_hint {
            recommendations.push(
                "[P2] Graphify builds a persistent knowledge graph from code+docs. 5-71.5x token reduction per query on large repos."
                    .into(),
            );
        } else {
            recommendations.push(
                "[P3] Consider Graphify for knowledge graph support when working with mixed code+docs projects."
                    .into(),
            );
        }
    }

    // Priority 3 — Medium
    if !adapter_is_ready(adapters, "code-review-graph") {
        recommendations.push(
            "[P3] code-review-graph traces call graphs in SQLite for 6.8-49x savings on reviews and refactoring."
                .into(),
        );
    }

    if !adapter_is_ready(adapters, "toonify") {
        recommendations.push(
            "[P3] Toonify converts JSON/CSV to lossless TOON format (30-60% reduction, +4pp accuracy vs JSON)."
                .into(),
        );
    }

    if !adapter_is_ready(adapters, "context-mode") {
        recommendations.push(
            "[P3] Context-Mode sandboxes tool output in SQLite (98% reduction). Data is deferred, never lost."
                .into(),
        );
    }

    // Priority 4 — Optional
    if !adapter_is_ready(adapters, "rolling-context") {
        recommendations.push(
            "[P4] Consider Rolling Context for long sessions where compaction starts erasing important history."
                .into(),
        );
    }

    if !adapter_is_ready(adapters, "token-optimizer") {
        recommendations.push(
            "[P4] Add Token Optimizer for audits of hidden context overhead and compaction survival."
                .into(),
        );
    }

    if !adapter_is_ready(adapters, "claude-pulse") {
        recommendations.push(
            "[P4] Add claude-pulse for usage analytics, with `distill statusline` as the local fallback."
                .into(),
        );
    }

    recommendations
}

fn build_stack_plan(
    tools: &[ToolStatus],
    adapters: &[AdapterStatus],
    repo_stats: &RepoStats,
) -> Vec<LayerRecommendation> {
    let shell_rewriters = tools
        .iter()
        .filter(|tool| tool.found && tool.conflict_class == Some("shell_rewriter"))
        .map(|tool| tool.name)
        .collect::<Vec<_>>();

    vec![
        LayerRecommendation {
            layer: "retrieval".into(),
            selection: if adapter_is_ready(adapters, "grepai") {
                "grepai".into()
            } else if repo_stats.large_repo_hint {
                "recommend grepai".into()
            } else {
                "optional for now".into()
            },
            reason: if adapter_is_ready(adapters, "grepai") {
                "Semantic retrieval is already available.".into()
            } else if repo_stats.large_repo_hint {
                "Larger repos benefit most from targeted semantic search before broad reads.".into()
            } else {
                "Repo size does not force this layer yet, but it remains the best upgrade for exploration-heavy sessions.".into()
            },
        },
        LayerRecommendation {
            layer: "shell_compression".into(),
            selection: match shell_rewriters.as_slice() {
                [] => "recommend rtk".into(),
                [single] => (*single).into(),
                many => format!("manual cleanup required ({})", many.join(", ")),
            },
            reason: match shell_rewriters.as_slice() {
                [] => "RTK is the preferred single owner for Bash output rewriting.".into(),
                [_] => "Exactly one shell rewriter is installed, which avoids PreToolUse conflicts.".into(),
                _ => "More than one shell rewriter is installed, so stack precision and savings are at risk.".into(),
            },
        },
        LayerRecommendation {
            layer: "long_session".into(),
            selection: if adapter_is_ready(adapters, "rolling-context") {
                "rolling-context".into()
            } else {
                "optional / recommend for long sessions".into()
            },
            reason: if adapter_is_ready(adapters, "rolling-context") {
                "Long-session compression is available.".into()
            } else {
                "Add this when compaction decay becomes visible in multi-hour work.".into()
            },
        },
        LayerRecommendation {
            layer: "context_audit".into(),
            selection: if adapter_is_ready(adapters, "token-optimizer") {
                "token-optimizer".into()
            } else {
                "optional / recommend for audits".into()
            },
            reason: if adapter_is_ready(adapters, "token-optimizer") {
                "Audit tooling is available for hidden overhead checks.".into()
            } else {
                "Useful when you need to prove where tokens are being spent without weakening context quality.".into()
            },
        },
        LayerRecommendation {
            layer: "knowledge_graph".into(),
            selection: if adapter_is_ready(adapters, "graphify") {
                "graphify".into()
            } else if repo_stats.large_repo_hint {
                "recommend graphify".into()
            } else {
                "optional".into()
            },
            reason: if adapter_is_ready(adapters, "graphify") {
                "Knowledge graph is available for persistent codebase understanding.".into()
            } else {
                "Graphify builds a knowledge graph from code+docs for 5-71.5x savings per query. Complements GrepAI.".into()
            },
        },
        LayerRecommendation {
            layer: "structural_graph".into(),
            selection: if adapter_is_ready(adapters, "code-review-graph") {
                "code-review-graph".into()
            } else {
                "optional / recommend for reviews".into()
            },
            reason: if adapter_is_ready(adapters, "code-review-graph") {
                "Call graph analysis is available for targeted file reads.".into()
            } else {
                "Traces callers/callees/tests via tree-sitter AST for 6.8-49x savings on reviews.".into()
            },
        },
        LayerRecommendation {
            layer: "data_compression".into(),
            selection: if adapter_is_ready(adapters, "toonify") {
                "toonify".into()
            } else {
                "optional / recommend for structured data".into()
            },
            reason: if adapter_is_ready(adapters, "toonify") {
                "Lossless TOON format compression is active for structured data.".into()
            } else {
                "Converts JSON/CSV/YAML to TOON format: 30-60% reduction with lossless round-trip.".into()
            },
        },
        LayerRecommendation {
            layer: "context_sandbox".into(),
            selection: if adapter_is_ready(adapters, "context-mode") {
                "context-mode".into()
            } else {
                "optional / recommend for tool-heavy workflows".into()
            },
            reason: if adapter_is_ready(adapters, "context-mode") {
                "Tool output is sandboxed in SQLite for 98% context reduction.".into()
            } else {
                "Context-Mode defers tool output to SQLite FTS5 instead of context window. Data preserved, not lost.".into()
            },
        },
        LayerRecommendation {
            layer: "status_visibility".into(),
            selection: if adapter_is_ready(adapters, "claude-pulse") {
                "claude-pulse".into()
            } else {
                "distill fallback statusline".into()
            },
            reason: if adapter_is_ready(adapters, "claude-pulse") {
                "claude-pulse can provide richer usage analytics and historical visibility.".into()
            } else {
                "Fallback keeps local status visibility alive until claude-pulse is installed for analytics.".into()
            },
        },
    ]
}

fn build_savings_estimate(adapters: &[AdapterStatus], project_root: &Path) -> Vec<SavingsEntry> {
    let claudeignore_exists = project_root.join(".claudeignore").exists();
    vec![
        SavingsEntry {
            technique: ".claudeignore".into(),
            status: if claudeignore_exists { "active" } else { "missing" }.into(),
            category: "input (startup)".into(),
            estimated_saving: "30-40%".into(),
            precision_effect: "improves (removes noise)".into(),
        },
        SavingsEntry {
            technique: "RTK / shell compression".into(),
            status: if adapter_is_ready(adapters, "rtk") { "active" } else { "missing" }.into(),
            category: "input (shell output)".into(),
            estimated_saving: "60-90%".into(),
            precision_effect: "neutral (errors preserved)".into(),
        },
        SavingsEntry {
            technique: "GrepAI semantic search".into(),
            status: if adapter_is_ready(adapters, "grepai") { "active" } else { "missing" }.into(),
            category: "input (file search)".into(),
            estimated_saving: "97% input tokens".into(),
            precision_effect: "improves (+12.5% accuracy)".into(),
        },
        SavingsEntry {
            technique: "Graphify knowledge graph".into(),
            status: if adapter_is_ready(adapters, "graphify") { "active" } else { "missing" }.into(),
            category: "input (file reads)".into(),
            estimated_saving: "5-71.5x per query".into(),
            precision_effect: "improves (recall 1.0)".into(),
        },
        SavingsEntry {
            technique: "code-review-graph".into(),
            status: if adapter_is_ready(adapters, "code-review-graph") { "active" } else { "missing" }.into(),
            category: "input (reviews)".into(),
            estimated_saving: "6.8-49x".into(),
            precision_effect: "neutral (100% affected code)".into(),
        },
        SavingsEntry {
            technique: "Toonify TOON format".into(),
            status: if adapter_is_ready(adapters, "toonify") { "active" } else { "missing" }.into(),
            category: "input (structured data)".into(),
            estimated_saving: "30-60%".into(),
            precision_effect: "improves (+4pp accuracy vs JSON)".into(),
        },
        SavingsEntry {
            technique: "Context-Mode sandbox".into(),
            status: if adapter_is_ready(adapters, "context-mode") { "active" } else { "missing" }.into(),
            category: "input (tool output)".into(),
            estimated_saving: "98%".into(),
            precision_effect: "neutral (data in SQLite)".into(),
        },
        SavingsEntry {
            technique: "Rolling Context".into(),
            status: if adapter_is_ready(adapters, "rolling-context") { "active" } else { "missing" }.into(),
            category: "session continuity".into(),
            estimated_saving: "extends sessions 2-3x".into(),
            precision_effect: "improves (preserves recent context)".into(),
        },
    ]
}

fn configured_tools(
    config_files: &[CandidateFile],
    warnings: &mut Vec<String>,
) -> Result<Vec<ConfiguredTool>> {
    let mut by_tool: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for candidate in config_files
        .iter()
        .filter(|candidate| candidate.scan_for_tool_refs && candidate.path.exists())
    {
        let raw = fs::read_to_string(&candidate.path)
            .with_context(|| format!("Failed to read {}", candidate.path.display()))?;
        let json = match serde_json::from_str::<Value>(&raw) {
            Ok(json) => json,
            Err(error) => {
                warnings.push(format!(
                    "Could not parse `{}` as JSON while auditing config references: {}",
                    candidate.path.display(),
                    error
                ));
                continue;
            }
        };

        let mut strings = Vec::new();
        collect_string_values(&json, &mut strings);
        for spec in TOOL_SPECS {
            if strings.iter().any(|value| {
                spec.aliases
                    .iter()
                    .any(|alias| contains_tool_token(value, alias))
            }) {
                by_tool
                    .entry(spec.name.to_string())
                    .or_default()
                    .insert(format!(
                        "{} ({})",
                        candidate.label,
                        candidate.path.display()
                    ));
            }
        }
    }

    Ok(by_tool
        .into_iter()
        .map(|(name, locations)| ConfiguredTool {
            conflict_class: tool_spec_by_name(&name).and_then(|spec| spec.conflict_class),
            name,
            locations: locations.into_iter().collect(),
        })
        .collect())
}

fn collect_string_values(value: &Value, acc: &mut Vec<String>) {
    match value {
        Value::String(value) => acc.push(value.to_string()),
        Value::Array(values) => {
            for value in values {
                collect_string_values(value, acc);
            }
        }
        Value::Object(values) => {
            for value in values.values() {
                collect_string_values(value, acc);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn contains_tool_token(value: &str, needle: &str) -> bool {
    let value = value.to_ascii_lowercase();
    let needle = needle.to_ascii_lowercase();

    for (index, _) in value.match_indices(&needle) {
        let start_ok = value[..index]
            .chars()
            .next_back()
            .map(is_token_boundary)
            .unwrap_or(true);
        let end_ok = value[index + needle.len()..]
            .chars()
            .next()
            .map(is_token_boundary)
            .unwrap_or(true);
        if start_ok && end_ok {
            return true;
        }
    }

    false
}

fn is_token_boundary(ch: char) -> bool {
    !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-'
}

fn generated_settings_object(rtk_installed: bool, project_root: &Path) -> Map<String, Value> {
    let mut obj = json!({
        "env": {
            "DISTILL_ENABLED": "1"
        },
        "statusLine": {
            "type": "command",
            "command": CURRENT_STATUSLINE_COMMAND
        }
    });

    if !rtk_installed {
        let hook_path = project_root
            .join(".claude")
            .join("hooks")
            .join("distill-bash-cap.sh");
        let hook_command = format!("bash \"{}\"", hook_path.display());
        obj["hooks"] = json!({
            "PreToolUse": [
                {
                    "matcher": "Bash",
                    "hooks": [
                        {
                            "type": "command",
                            "command": hook_command
                        }
                    ]
                }
            ]
        });
    }

    obj.as_object()
        .cloned()
        .expect("generated settings should always be a JSON object")
}

fn merge_settings(
    mut existing: Map<String, Value>,
    generated: &Map<String, Value>,
) -> (Map<String, Value>, Vec<String>) {
    let mut notes = Vec::new();

    let generated_env = generated
        .get("env")
        .and_then(Value::as_object)
        .expect("generated env should be an object");
    match existing.get_mut("env") {
        Some(Value::Object(env_map)) => {
            for (key, value) in generated_env {
                let changed = env_map.get(key) != Some(value);
                env_map.insert(key.clone(), value.clone());
                if changed {
                    notes.push(format!("Set `env.{key}` to the distill baseline value."));
                }
            }
        }
        Some(_) => {
            existing.insert("env".into(), Value::Object(generated_env.clone()));
            notes.push(
                "Replaced a non-object `env` entry with the distill environment baseline.".into(),
            );
        }
        None => {
            existing.insert("env".into(), Value::Object(generated_env.clone()));
            notes.push("Added `env.DISTILL_ENABLED=1`.".into());
        }
    }

    let generated_statusline = generated
        .get("statusLine")
        .cloned()
        .expect("generated statusLine should always exist");
    match existing.get("statusLine") {
        None => {
            existing.insert("statusLine".into(), generated_statusline);
            notes.push("Added the distill fallback status line.".into());
        }
        Some(statusline) if is_legacy_distill_statusline(statusline) => {
            existing.insert("statusLine".into(), generated_statusline);
            notes.push(
                "Upgraded the legacy distill status line to the built-in `distill statusline` command."
                    .into(),
            );
        }
        Some(_) => {
            notes.push(
                "Preserved the existing `statusLine` entry instead of overwriting a custom status line."
                    .into(),
            );
        }
    }

    (existing, notes)
}

fn is_legacy_distill_statusline(statusline: &Value) -> bool {
    statusline
        .as_object()
        .and_then(|object| object.get("command"))
        .and_then(Value::as_str)
        .map(|command| {
            command.contains("distill statusline") || command == LEGACY_STATUSLINE_COMMAND
        })
        .unwrap_or(false)
}

fn write_pretty_json(path: &Path, value: &Value) -> Result<()> {
    let mut rendered = serde_json::to_string_pretty(value)?;
    rendered.push('\n');
    fs::write(path, rendered).with_context(|| format!("Failed writing {}", path.display()))
}

fn read_json_object(path: &Path) -> Result<Option<Map<String, Value>>> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("Failed reading {}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let value = serde_json::from_str::<Value>(&raw)
        .with_context(|| format!("Failed parsing {}", path.display()))?;
    match value {
        Value::Object(object) => Ok(Some(object)),
        _ => anyhow::bail!("Expected a JSON object in {}", path.display()),
    }
}

fn backup_existing_file(path: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .context("Could not determine parent directory for backup")?;
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("settings");
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("json");
    let backup = parent.join(format!(
        "{stem}.distill.backup.{}.{}",
        unix_timestamp(),
        extension
    ));
    fs::copy(path, &backup).with_context(|| {
        format!(
            "Failed to create backup from {} to {}",
            path.display(),
            backup.display()
        )
    })?;
    Ok(backup)
}

fn render_notes(scope: Scope, applied_notes: &[String], backup_path: Option<&Path>) -> String {
    let mut output = String::new();
    output.push_str("# distill generated notes\n\n");
    output.push_str(&format!("Scope: {}\n\n", scope.notes_label()));
    output.push_str("Actions applied:\n");
    for note in applied_notes {
        output.push_str("- ");
        output.push_str(note);
        output.push('\n');
    }
    if let Some(path) = backup_path {
        output.push_str("\nBackup:\n");
        output.push_str("- ");
        output.push_str(&path.display().to_string());
        output.push('\n');
    }
    output.push_str("\nRecommended stack:\n");
    for spec in ADAPTER_SPECS {
        output.push_str("- ");
        output.push_str(spec.name);
        output.push_str(" — ");
        output.push_str(spec.role);
        output.push('\n');
        output.push_str("  install: `");
        output.push_str(spec.install_command);
        output.push_str("`\n");
        output.push_str("  source: ");
        output.push_str(spec.official_source);
        output.push('\n');
    }
    output.push_str(
        "\nImportant: keep only one shell rewriter active at a time, with RTK as the preferred Bash owner.\n",
    );

    output.push_str("\n## Compact Instructions (add to your CLAUDE.md)\n\n");
    output.push_str("Add this section to preserve critical context during auto-compaction:\n\n");
    output.push_str("    ## Compact Instructions\n");
    output.push_str("    When compacting, preserve: all modified file paths, current test results,\n");
    output.push_str("    remaining TODO items, error messages being debugged, and architectural\n");
    output.push_str("    decisions made this session.\n");

    output.push_str("\n## Zero-Precision-Loss Optimization Reference\n\n");
    output.push_str("| Layer | Tool | Savings | Precision Effect |\n");
    output.push_str("|-------|------|---------|------------------|\n");
    output.push_str("| File exclusion | .claudeignore | 30-40% startup | Removes noise |\n");
    output.push_str("| Shell compression | RTK | 60-90% shell | Preserves errors |\n");
    output.push_str("| Semantic search | GrepAI | 97% input | +12.5% accuracy |\n");
    output.push_str("| Knowledge graph | Graphify | 5-71x/query | Recall 1.0 |\n");
    output.push_str("| Structural graph | code-review-graph | 6.8-49x | 100% affected code |\n");
    output.push_str("| Data compression | Toonify (TOON) | 30-60% JSON | +4pp accuracy |\n");
    output.push_str("| Context sandbox | Context-Mode | 98% tool output | Data in SQLite |\n");
    output.push_str("| Session continuity | Rolling Context | Extends 2-3x | Preserves recent |\n");

    output
}

fn current_shell() -> Option<String> {
    env::var("SHELL").ok().or_else(|| env::var("COMSPEC").ok())
}

fn candidate_config_files(project_root: &Path, home: Option<&Path>) -> Vec<CandidateFile> {
    let mut files = Vec::new();
    if let Some(home) = home {
        files.push(CandidateFile {
            label: "user_settings",
            path: home.join(".claude").join("settings.json"),
            scan_for_tool_refs: true,
        });
    }
    files.push(CandidateFile {
        label: "project_settings",
        path: project_root.join(".claude").join("settings.json"),
        scan_for_tool_refs: true,
    });
    files.push(CandidateFile {
        label: "local_settings",
        path: project_root.join(".claude").join("settings.local.json"),
        scan_for_tool_refs: true,
    });
    files.push(CandidateFile {
        label: "mcp_config",
        path: project_root.join(".mcp.json"),
        scan_for_tool_refs: true,
    });
    files.push(CandidateFile {
        label: "marketplace_manifest",
        path: project_root.join(".claude-plugin").join("marketplace.json"),
        scan_for_tool_refs: false,
    });
    files.push(CandidateFile {
        label: "plugin_manifest",
        path: project_root
            .join("plugins")
            .join("distill-stack")
            .join(".claude-plugin")
            .join("plugin.json"),
        scan_for_tool_refs: false,
    });
    files
}

fn scan_repo_stats(root: &Path) -> Result<RepoStats> {
    let mut file_count = 0usize;
    visit_dir(root, &mut file_count)?;
    Ok(RepoStats {
        file_count,
        large_repo_hint: file_count >= 1_500,
    })
}

fn visit_dir(path: &Path, file_count: &mut usize) -> Result<()> {
    for entry in fs::read_dir(path).with_context(|| format!("Failed to read {}", path.display()))? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let entry_path = entry.path();
        if file_type.is_dir() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if IGNORED_REPO_DIRS.contains(&name.as_ref()) {
                continue;
            }
            visit_dir(&entry_path, file_count)?;
        } else if file_type.is_file() {
            *file_count += 1;
        }
    }
    Ok(())
}

fn which_like(bin: &str) -> Option<String> {
    let path = env::var_os("PATH")?;
    let candidates = env::split_paths(&path).flat_map(|dir| candidate_names(&dir, bin));
    for candidate in candidates {
        if candidate.is_file() {
            return Some(candidate.display().to_string());
        }
    }
    None
}

fn candidate_names(dir: &Path, bin: &str) -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        vec![
            dir.join(format!("{bin}.exe")),
            dir.join(format!("{bin}.cmd")),
            dir.join(bin),
        ]
    }
    #[cfg(not(windows))]
    {
        vec![dir.join(bin)]
    }
}

fn settings_path_from(scope: Scope, cwd: &Path, home: Option<&Path>) -> Result<PathBuf> {
    let path = match scope {
        Scope::User => home
            .context("Could not determine home directory")?
            .join(".claude")
            .join(scope.settings_filename()),
        Scope::Project | Scope::Local => project_root_from(cwd)
            .join(".claude")
            .join(scope.settings_filename()),
    };
    Ok(path)
}

fn project_root_from(cwd: &Path) -> PathBuf {
    find_git_root(cwd).unwrap_or_else(|| cwd.to_path_buf())
}

fn find_git_root(start: &Path) -> Option<PathBuf> {
    for path in start.ancestors() {
        let marker = path.join(".git");
        if marker.exists() {
            return Some(path.to_path_buf());
        }
    }
    None
}

fn ensure_gitignore_entries(path: &Path, entries: &[&str]) -> Result<bool> {
    let mut content = fs::read_to_string(path).unwrap_or_default();
    let mut additions = Vec::new();

    for entry in entries {
        if !gitignore_contains_entries(path, &[*entry]) {
            additions.push(*entry);
        }
    }

    if additions.is_empty() {
        return Ok(false);
    }

    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    if !content.contains("# distill local artifacts") {
        content.push_str("# distill local artifacts\n");
    }
    for entry in additions {
        content.push_str(entry);
        content.push('\n');
    }

    fs::write(path, content).with_context(|| format!("Failed writing {}", path.display()))?;
    Ok(true)
}

fn gitignore_contains_entries(path: &Path, entries: &[&str]) -> bool {
    let Ok(content) = fs::read_to_string(path) else {
        return false;
    };
    entries
        .iter()
        .all(|entry| content.lines().any(|line| line.trim() == *entry))
}

fn tool_spec_by_name(name: &str) -> Option<ToolSpec> {
    TOOL_SPECS.iter().copied().find(|spec| spec.name == name)
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time should be after UNIX_EPOCH")
        .as_secs()
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("USERPROFILE").map(PathBuf::from))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_preserves_custom_keys_and_sets_env() {
        let existing = json!({
            "statusLine": {
                "type": "command",
                "command": "custom-status"
            },
            "env": {
                "FOO": "bar"
            },
            "permissions": {
                "allow": ["Read"]
            }
        })
        .as_object()
        .cloned()
        .unwrap();

        let (merged, notes) = merge_settings(existing, &generated_settings_object(false, Path::new(".")));

        assert_eq!(
            merged
                .get("statusLine")
                .and_then(|value| value.get("command"))
                .and_then(Value::as_str),
            Some("custom-status")
        );
        assert_eq!(
            merged
                .get("env")
                .and_then(|value| value.get("FOO"))
                .and_then(Value::as_str),
            Some("bar")
        );
        assert_eq!(
            merged
                .get("env")
                .and_then(|value| value.get("DISTILL_ENABLED"))
                .and_then(Value::as_str),
            Some("1")
        );
        assert!(merged.get("permissions").is_some());
        assert!(notes
            .iter()
            .any(|note| note.contains("Preserved the existing `statusLine`")));
    }

    #[test]
    fn merge_upgrades_legacy_statusline() {
        let existing = json!({
            "statusLine": {
                "type": "command",
                "command": LEGACY_STATUSLINE_COMMAND
            }
        })
        .as_object()
        .cloned()
        .unwrap();

        let (merged, _) = merge_settings(existing, &generated_settings_object(false, Path::new(".")));

        assert_eq!(
            merged
                .get("statusLine")
                .and_then(|value| value.get("command"))
                .and_then(Value::as_str),
            Some(CURRENT_STATUSLINE_COMMAND)
        );
    }

    #[test]
    fn detects_tool_tokens_in_json_strings() {
        let value = json!({
            "statusLine": {
                "command": "command -v claude-pulse >/dev/null 2>&1 && claude-pulse || distill statusline"
            },
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [
                            {
                                "type": "command",
                                "command": "rtk --compress"
                            }
                        ]
                    }
                ]
            }
        });

        let temp_root = test_dir("tool-ref");
        fs::create_dir_all(temp_root.join(".claude")).unwrap();
        fs::write(
            temp_root.join(".claude").join("settings.json"),
            serde_json::to_string_pretty(&value).unwrap(),
        )
        .unwrap();

        let files = vec![CandidateFile {
            label: "project_settings",
            path: temp_root.join(".claude").join("settings.json"),
            scan_for_tool_refs: true,
        }];

        let refs = configured_tools(&files, &mut Vec::new()).unwrap();
        let names = refs
            .into_iter()
            .map(|item| item.name)
            .collect::<BTreeSet<_>>();
        assert!(names.contains("rtk"));
        assert!(names.contains("claude-pulse"));

        fs::remove_dir_all(temp_root).unwrap();
    }

    #[test]
    fn detects_adapter_aliases_in_json_strings() {
        let value = json!({
            "mcpServers": {
                "tokenOptimizer": {
                    "command": "token-optimizer-mcp",
                    "args": ["--stdio"]
                }
            },
            "hooks": {
                "SessionStart": [
                    {
                        "hooks": [
                            {
                                "type": "command",
                                "command": "claude-rolling-context --mode proxy"
                            }
                        ]
                    }
                ]
            }
        });

        let temp_root = test_dir("adapter-alias");
        fs::create_dir_all(temp_root.join(".claude")).unwrap();
        fs::write(
            temp_root.join(".claude").join("settings.json"),
            serde_json::to_string_pretty(&value).unwrap(),
        )
        .unwrap();

        let files = vec![CandidateFile {
            label: "project_settings",
            path: temp_root.join(".claude").join("settings.json"),
            scan_for_tool_refs: true,
        }];

        let refs = configured_tools(&files, &mut Vec::new()).unwrap();
        let names = refs
            .into_iter()
            .map(|item| item.name)
            .collect::<BTreeSet<_>>();
        assert!(names.contains("token-optimizer"));
        assert!(names.contains("rolling-context"));

        fs::remove_dir_all(temp_root).unwrap();
    }

    #[test]
    fn adapter_statuses_merge_binary_and_probe_evidence() {
        let project_root = test_dir("adapter-project");
        let home = test_dir("adapter-home");
        fs::create_dir_all(project_root.join(".claude")).unwrap();
        fs::create_dir_all(home.join(".token-optimizer")).unwrap();
        fs::create_dir_all(home.join(".claude").join("plugins").join("cache")).unwrap();
        fs::create_dir_all(
            home.join(".claude")
                .join("plugins")
                .join("cache")
                .join("rolling-context-marketplace"),
        )
        .unwrap();
        fs::write(project_root.join(".grepairc.json"), "{}\n").unwrap();

        let tools = TOOL_SPECS
            .iter()
            .map(|spec| ToolStatus {
                name: spec.name,
                found: false,
                path: None,
                role: spec.role,
                conflict_class: spec.conflict_class,
            })
            .collect::<Vec<_>>();
        let configured = vec![ConfiguredTool {
            name: "rtk".into(),
            conflict_class: Some("shell_rewriter"),
            locations: vec!["user_settings (/tmp/home/.claude/settings.json)".into()],
        }];

        let adapters = adapter_statuses(&project_root, Some(&home), &tools, &configured);
        let by_name = adapters
            .into_iter()
            .map(|adapter| (adapter.name, adapter))
            .collect::<BTreeMap<_, _>>();

        assert!(by_name.get("grepai").unwrap().configured);
        assert!(by_name.get("rtk").unwrap().configured);
        assert!(by_name.get("rolling-context").unwrap().installed);
        assert!(by_name.get("token-optimizer").unwrap().installed);
        assert!(!by_name.get("claude-pulse").unwrap().installed);

        fs::remove_dir_all(project_root).unwrap();
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn uses_git_root_for_project_scoped_settings() {
        let root = test_dir("git-root");
        let nested = root.join("nested").join("deeper");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(&nested).unwrap();

        let result =
            settings_path_from(Scope::Local, &nested, Some(Path::new("/tmp/home"))).unwrap();
        assert_eq!(result, root.join(".claude").join("settings.local.json"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ensure_gitignore_entries_is_idempotent() {
        let root = test_dir("gitignore");
        let gitignore = root.join(".gitignore");
        fs::create_dir_all(&root).unwrap();
        fs::write(&gitignore, "target/\n").unwrap();

        assert!(ensure_gitignore_entries(&gitignore, &[LOCAL_SETTINGS_IGNORE]).unwrap());
        assert!(!ensure_gitignore_entries(&gitignore, &[LOCAL_SETTINGS_IGNORE]).unwrap());
        let content = fs::read_to_string(&gitignore).unwrap();
        assert_eq!(
            content
                .lines()
                .filter(|line| line.trim() == LOCAL_SETTINGS_IGNORE)
                .count(),
            1
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lean_args_add_minimal_defaults() {
        let args = vec!["-p".into(), "hello".into()];
        let final_args = assemble_lean_claude_args(&args, Path::new("/tmp/project"));

        assert_eq!(final_args[0], "--disable-slash-commands");
        assert!(final_args.iter().any(|arg| arg == "--strict-mcp-config"));
        assert!(final_args.iter().any(|arg| arg == "--setting-sources"));
        assert!(final_args.iter().any(|arg| arg == "local"));
        assert!(final_args.iter().any(|arg| arg == "--add-dir"));
        assert!(final_args.iter().any(|arg| arg == "/tmp/project"));
        assert!(final_args.iter().any(|arg| arg == "--append-system-prompt"));
        assert_eq!(final_args.last().map(String::as_str), Some("hello"));
    }

    #[test]
    fn lean_args_respect_user_overrides() {
        let args = vec![
            "--disable-slash-commands".into(),
            "--strict-mcp-config".into(),
            "--setting-sources".into(),
            "project,local".into(),
            "--add-dir".into(),
            "/tmp/custom".into(),
            "--system-prompt".into(),
            "custom".into(),
            "-p".into(),
            "hello".into(),
        ];
        let final_args = assemble_lean_claude_args(&args, Path::new("/tmp/project"));

        assert_eq!(
            final_args
                .iter()
                .filter(|arg| arg.as_str() == "--disable-slash-commands")
                .count(),
            1
        );
        assert_eq!(
            final_args
                .iter()
                .filter(|arg| arg.as_str() == "--strict-mcp-config")
                .count(),
            1
        );
        assert_eq!(
            final_args
                .iter()
                .filter(|arg| arg.as_str() == "--setting-sources")
                .count(),
            1
        );
        assert_eq!(
            final_args
                .iter()
                .filter(|arg| arg.as_str() == "--add-dir")
                .count(),
            1
        );
        assert!(!final_args.iter().any(|arg| arg == "--append-system-prompt"));
        assert!(final_args.iter().any(|arg| arg == "/tmp/custom"));
        assert!(final_args.iter().any(|arg| arg == "project,local"));
    }

    fn test_dir(label: &str) -> PathBuf {
        env::temp_dir().join(format!(
            "distill-test-{label}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }
}

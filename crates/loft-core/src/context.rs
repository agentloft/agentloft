//! Workspace context inspector: discovers agent rules (`AGENTS.md`,
//! `CLAUDE.md`, `GEMINI.md`, `.cursorrules`, `.agentloft/config.toml`),
//! `SKILL.md` skills across project & user folders, and configured MCP servers
//! (with secret env values strictly redacted to key names only).

use crate::{Core, CoreResult};
use loft_protocol::{
    ContextFile, ContextFileKind, McpServerSummary, ProjectId, PromptScope, WorkspaceContext,
};
use std::path::{Path, PathBuf};

impl Core {
    pub(crate) fn inspect_workspace_context(
        &self,
        project_id: Option<&ProjectId>,
    ) -> CoreResult<WorkspaceContext> {
        let project_root = match project_id {
            Some(id) => self
                .with_store(|s| s.project(id))?
                .map(|p| PathBuf::from(p.root_path)),
            None => None,
        };
        let home = std::env::home_dir();
        Ok(collect_context(project_root.as_deref(), home.as_deref()))
    }
}

pub(crate) fn collect_context(
    project_root: Option<&Path>,
    home: Option<&Path>,
) -> WorkspaceContext {
    let mut rules = Vec::new();
    let mut skills = Vec::new();
    let mut mcp_servers = Vec::new();

    if let Some(root) = project_root {
        let project_rules: &[(&str, &str, ContextFileKind)] = &[
            (
                "AGENTS.md",
                "Project instructions for coding agents",
                ContextFileKind::Rule,
            ),
            (
                "CLAUDE.md",
                "Project instructions for Claude Code",
                ContextFileKind::Rule,
            ),
            (
                "GEMINI.md",
                "Project instructions for Gemini / Antigravity",
                ContextFileKind::Rule,
            ),
            (
                ".cursorrules",
                "Cursor project rules",
                ContextFileKind::Rule,
            ),
            (
                ".agentloft/config.toml",
                "Worktree setup scripts & project actions",
                ContextFileKind::Config,
            ),
            (
                ".mcp.json",
                "Project MCP server definitions",
                ContextFileKind::Config,
            ),
        ];
        for &(rel, desc, kind) in project_rules {
            let full = root.join(rel);
            let meta = std::fs::metadata(&full).ok();
            rules.push(ContextFile {
                name: rel.to_owned(),
                rel_path: rel.to_owned(),
                abs_path: full.to_string_lossy().into_owned(),
                description: desc.to_owned(),
                kind,
                scope: PromptScope::Project,
                exists: meta.as_ref().is_some_and(|m| m.is_file()),
                size: meta.map(|m| m.len()).unwrap_or(0),
            });
        }

        for dir_rel in [".claude/skills", ".agents/skills", ".agentloft/skills"] {
            scan_skills_dir(
                &root.join(dir_rel),
                Some(root),
                PromptScope::Project,
                &mut skills,
            );
        }

        let mcp_json = root.join(".mcp.json");
        if let Ok(raw) = std::fs::read_to_string(&mcp_json) {
            parse_mcp_json(&raw, ".mcp.json", PromptScope::Project, &mut mcp_servers);
        }
    }

    if let Some(home) = home {
        let user_rules: &[(&str, &str)] = &[
            (".claude/CLAUDE.md", "Global Claude Code instructions"),
            (".codex/AGENTS.md", "Global Codex instructions"),
            (".gemini/GEMINI.md", "Global Gemini instructions"),
        ];
        for &(rel, desc) in user_rules {
            let full = home.join(rel);
            let meta = std::fs::metadata(&full).ok();
            let exists = meta.as_ref().is_some_and(|m| m.is_file());
            if exists {
                rules.push(ContextFile {
                    name: format!("~/{rel}"),
                    rel_path: format!("~/{rel}"),
                    abs_path: full.to_string_lossy().into_owned(),
                    description: desc.to_owned(),
                    kind: ContextFileKind::Rule,
                    scope: PromptScope::User,
                    exists: true,
                    size: meta.map(|m| m.len()).unwrap_or(0),
                });
            }
        }

        for dir_rel in [
            ".claude/skills",
            ".codex/skills",
            ".agents/skills",
            ".gemini/antigravity-cli/skills",
        ] {
            scan_skills_dir(&home.join(dir_rel), None, PromptScope::User, &mut skills);
        }

        for (rel, label) in [
            (".claude.json", "~/.claude.json"),
            (".claude/settings.json", "~/.claude/settings.json"),
        ] {
            if let Ok(raw) = std::fs::read_to_string(home.join(rel)) {
                parse_mcp_json(&raw, label, PromptScope::User, &mut mcp_servers);
            }
        }
        if let Ok(raw) = std::fs::read_to_string(home.join(".codex/config.toml")) {
            parse_codex_mcp_toml(
                &raw,
                "~/.codex/config.toml",
                PromptScope::User,
                &mut mcp_servers,
            );
        }
    }

    skills.sort_by_key(|s| (s.scope != PromptScope::Project, s.name.to_lowercase()));
    mcp_servers.sort_by_key(|m| (m.scope != PromptScope::Project, m.name.to_lowercase()));

    WorkspaceContext {
        rules,
        skills,
        mcp_servers,
    }
}

fn scan_skills_dir(
    dir: &Path,
    project_root: Option<&Path>,
    scope: PromptScope,
    out: &mut Vec<ContextFile>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let skill_md = if path.is_dir() {
            path.join("SKILL.md")
        } else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(&skill_md) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let fallback_name = entry.file_name().to_string_lossy().into_owned();
        let raw = std::fs::read_to_string(&skill_md).unwrap_or_default();
        let (name, description) = parse_skill_frontmatter(&raw, &fallback_name);
        let rel_path = project_root
            .and_then(|root| skill_md.strip_prefix(root).ok())
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|| skill_md.to_string_lossy().into_owned());
        out.push(ContextFile {
            name,
            rel_path,
            abs_path: skill_md.to_string_lossy().into_owned(),
            description,
            kind: ContextFileKind::Skill,
            scope,
            exists: true,
            size: meta.len(),
        });
    }
}

fn parse_skill_frontmatter(raw: &str, fallback_name: &str) -> (String, String) {
    let trimmed = raw.trim_start_matches('\u{feff}');
    let mut name = String::new();
    let mut description = String::new();
    if let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
        && let Some(end) = rest.find("\n---")
    {
        for line in rest[..end].lines() {
            if let Some((k, v)) = line.split_once(':') {
                let val = v.trim().trim_matches('"').trim_matches('\'').to_owned();
                match k.trim().to_ascii_lowercase().as_str() {
                    "name" => name = val,
                    "description" => description = val,
                    _ => {}
                }
            }
        }
    }
    if name.is_empty() {
        name = fallback_name.to_owned();
    }
    (name, description)
}

fn parse_mcp_json(raw: &str, source: &str, scope: PromptScope, out: &mut Vec<McpServerSummary>) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
        return;
    };
    let Some(servers) = v.get("mcpServers").and_then(|s| s.as_object()) else {
        return;
    };
    for (name, cfg) in servers {
        let Some(obj) = cfg.as_object() else {
            continue;
        };
        let (transport, target) = if let Some(url) = obj.get("url").and_then(|u| u.as_str()) {
            let t = obj
                .get("type")
                .and_then(|x| x.as_str())
                .unwrap_or("http")
                .to_owned();
            (t, url.to_owned())
        } else if let Some(cmd) = obj.get("command").and_then(|c| c.as_str()) {
            let args: Vec<&str> = obj
                .get("args")
                .and_then(|a| a.as_array())
                .map(|arr| arr.iter().filter_map(|x| x.as_str()).collect())
                .unwrap_or_default();
            let target = if args.is_empty() {
                cmd.to_owned()
            } else {
                format!("{cmd} {}", args.join(" "))
            };
            ("stdio".to_owned(), target)
        } else {
            continue;
        };
        let mut env_keys: Vec<String> = obj
            .get("env")
            .and_then(|e| e.as_object())
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        env_keys.sort();
        out.push(McpServerSummary {
            name: name.clone(),
            source: source.to_owned(),
            transport,
            target,
            env_keys,
            scope,
        });
    }
}

fn parse_codex_mcp_toml(
    raw: &str,
    source: &str,
    scope: PromptScope,
    out: &mut Vec<McpServerSummary>,
) {
    let Ok(val) = toml::from_str::<toml::Value>(raw) else {
        return;
    };
    let Some(servers) = val.get("mcp_servers").and_then(|s| s.as_table()) else {
        return;
    };
    for (name, cfg) in servers {
        let Some(tbl) = cfg.as_table() else {
            continue;
        };
        let (transport, target) = if let Some(url) = tbl.get("url").and_then(|u| u.as_str()) {
            ("http".to_owned(), url.to_owned())
        } else if let Some(cmd) = tbl.get("command").and_then(|c| c.as_str()) {
            let args: Vec<&str> = tbl
                .get("args")
                .and_then(|a| a.as_array())
                .map(|arr| arr.iter().filter_map(|x| x.as_str()).collect())
                .unwrap_or_default();
            let target = if args.is_empty() {
                cmd.to_owned()
            } else {
                format!("{cmd} {}", args.join(" "))
            };
            ("stdio".to_owned(), target)
        } else {
            continue;
        };
        let mut env_keys: Vec<String> = tbl
            .get("env")
            .and_then(|e| e.as_table())
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        env_keys.sort();
        out.push(McpServerSummary {
            name: name.clone(),
            source: source.to_owned(),
            transport,
            target,
            env_keys,
            scope,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_rules_skills_and_redacts_mcp_env_values() {
        let project = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();

        std::fs::write(project.path().join("AGENTS.md"), "# Rules\n").unwrap();
        let skill_dir = project.path().join(".claude/skills/deploy");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: deploy\ndescription: Ship to prod\n---\nSteps...",
        )
        .unwrap();
        std::fs::write(
            project.path().join(".mcp.json"),
            r#"{"mcpServers":{"linear":{"command":"npx","args":["-y","@linear/mcp"],"env":{"LINEAR_API_KEY":"super-secret"}}}}"#,
        )
        .unwrap();

        let codex_dir = home.path().join(".codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join("config.toml"),
            "[mcp_servers.docs]\nurl = \"https://docs.example.com/mcp\"\n",
        )
        .unwrap();

        let ctx = collect_context(Some(project.path()), Some(home.path()));
        assert!(ctx.rules.iter().any(|r| r.name == "AGENTS.md" && r.exists));
        assert!(ctx.rules.iter().any(|r| r.name == "CLAUDE.md" && !r.exists));

        assert_eq!(ctx.skills.len(), 1);
        assert_eq!(ctx.skills[0].name, "deploy");
        assert_eq!(ctx.skills[0].description, "Ship to prod");

        assert_eq!(ctx.mcp_servers.len(), 2);
        let linear = ctx.mcp_servers.iter().find(|m| m.name == "linear").unwrap();
        assert_eq!(linear.transport, "stdio");
        assert_eq!(linear.target, "npx -y @linear/mcp");
        assert_eq!(linear.env_keys, vec!["LINEAR_API_KEY"]);
        // Secret values never appear anywhere in the summary.
        let json = serde_json::to_string(&ctx).unwrap();
        assert!(!json.contains("super-secret"));
    }
}

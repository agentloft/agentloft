//! Reusable prompt library: Markdown files stored in
//! `<project>/.agentloft/prompts/<id>.md` (Project scope) and
//! `<home>/prompts/<id>.md` (User scope), with optional frontmatter:
//!
//! ```markdown
//! ---
//! name: Deep Code Review
//! description: Check diff for bugs and security issues
//! ---
//! Review the current changes carefully...
//! ```

use crate::{Core, CoreResult, internal};
use loft_protocol::{ErrorBody, ErrorCode, ProjectId, PromptScope, PromptTemplate};
use std::path::{Path, PathBuf};

fn bad(msg: impl Into<String>) -> ErrorBody {
    ErrorBody::new(ErrorCode::BadRequest, msg)
}

/// Sanitize a prompt id into a safe lowercase slug (`a-z`, `0-9`, `-`, `_`).
pub(crate) fn slugify(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn parse_markdown(id: String, raw: &str, scope: PromptScope) -> PromptTemplate {
    let trimmed = raw.trim_start_matches('\u{feff}');
    if let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
        && let Some(end) = rest.find("\n---")
    {
        let header = &rest[..end];
        let after = &rest[end + 4..];
        let body = after
            .strip_prefix("\r\n")
            .or_else(|| after.strip_prefix('\n'))
            .unwrap_or(after)
            .trim()
            .to_owned();
        let mut name = String::new();
        let mut description = String::new();
        for line in header.lines() {
            if let Some((k, v)) = line.split_once(':') {
                let val = v.trim().trim_matches('"').trim_matches('\'').to_owned();
                match k.trim().to_ascii_lowercase().as_str() {
                    "name" | "title" => name = val,
                    "description" | "desc" => description = val,
                    _ => {}
                }
            }
        }
        if name.is_empty() {
            name = id.clone();
        }
        return PromptTemplate {
            id,
            name,
            description,
            body,
            scope,
        };
    }
    PromptTemplate {
        name: id.clone(),
        id,
        description: String::new(),
        body: trimmed.trim().to_owned(),
        scope,
    }
}

fn format_markdown(name: &str, description: &str, body: &str) -> String {
    let mut out = String::from("---\n");
    out.push_str("name: ");
    out.push_str(&name.replace('\n', " "));
    out.push('\n');
    if !description.trim().is_empty() {
        out.push_str("description: ");
        out.push_str(&description.trim().replace('\n', " "));
        out.push('\n');
    }
    out.push_str("---\n\n");
    out.push_str(body.trim());
    out.push('\n');
    out
}

fn read_dir_prompts(dir: &Path, scope: PromptScope) -> Vec<PromptTemplate> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let id = slugify(stem);
        if id.is_empty() {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(&path) {
            out.push(parse_markdown(id, &raw, scope));
        }
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    out
}

impl Core {
    fn prompts_dir(
        &self,
        scope: PromptScope,
        project_id: Option<&ProjectId>,
    ) -> CoreResult<PathBuf> {
        match scope {
            PromptScope::User => {
                let base = self
                    .opts()
                    .config_file
                    .as_ref()
                    .and_then(|p| p.parent().map(Path::to_path_buf))
                    .or_else(|| self.opts().chats_dir.parent().map(Path::to_path_buf))
                    .unwrap_or_else(|| self.opts().chats_dir.clone());
                Ok(base.join("prompts"))
            }
            PromptScope::Project => {
                let id =
                    project_id.ok_or_else(|| bad("project_id is required for project prompts"))?;
                let project = self
                    .with_store(|s| s.project(id))?
                    .ok_or_else(|| ErrorBody::new(ErrorCode::NotFound, "project not found"))?;
                Ok(PathBuf::from(&project.root_path)
                    .join(".agentloft")
                    .join("prompts"))
            }
        }
    }

    pub(crate) fn list_prompts(
        &self,
        project_id: Option<&ProjectId>,
    ) -> CoreResult<Vec<PromptTemplate>> {
        let mut all = Vec::new();
        if let Some(pid) = project_id
            && let Ok(dir) = self.prompts_dir(PromptScope::Project, Some(pid))
        {
            all.extend(read_dir_prompts(&dir, PromptScope::Project));
        }
        let user_dir = self.prompts_dir(PromptScope::User, None)?;
        all.extend(read_dir_prompts(&user_dir, PromptScope::User));
        Ok(all)
    }

    pub(crate) fn save_prompt(
        &self,
        project_id: Option<&ProjectId>,
        scope: PromptScope,
        id: &str,
        name: &str,
        description: &str,
        body: &str,
    ) -> CoreResult<Vec<PromptTemplate>> {
        let name = name.trim();
        let body = body.trim();
        if name.is_empty() {
            return Err(bad("prompt needs a name"));
        }
        if body.is_empty() {
            return Err(bad("prompt body cannot be empty"));
        }
        let slug = slugify(if id.trim().is_empty() { name } else { id });
        if slug.is_empty() {
            return Err(bad("prompt id must contain letters or digits"));
        }
        let dir = self.prompts_dir(scope, project_id)?;
        std::fs::create_dir_all(&dir).map_err(internal)?;
        let path = dir.join(format!("{slug}.md"));
        let content = format_markdown(name, description, body);
        std::fs::write(&path, content).map_err(internal)?;
        self.list_prompts(project_id)
    }

    pub(crate) fn delete_prompt(
        &self,
        project_id: Option<&ProjectId>,
        scope: PromptScope,
        id: &str,
    ) -> CoreResult<Vec<PromptTemplate>> {
        let slug = slugify(id);
        if slug.is_empty() {
            return Err(bad("invalid prompt id"));
        }
        let dir = self.prompts_dir(scope, project_id)?;
        let path = dir.join(format!("{slug}.md"));
        if path.exists() {
            std::fs::remove_file(&path).map_err(internal)?;
        }
        self.list_prompts(project_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugifies_names_safely() {
        assert_eq!(slugify("Deep Code Review!"), "deep-code-review");
        assert_eq!(slugify("../etc/passwd"), "etc-passwd");
        assert_eq!(slugify("  fix_tests  "), "fix_tests");
    }

    #[test]
    fn round_trips_markdown_frontmatter() {
        let md = format_markdown(
            "Security Audit",
            "Look for injection and auth bugs",
            "Inspect every endpoint.\nReport issues with file:line.",
        );
        let parsed = parse_markdown("security-audit".into(), &md, PromptScope::User);
        assert_eq!(parsed.name, "Security Audit");
        assert_eq!(parsed.description, "Look for injection and auth bugs");
        assert_eq!(
            parsed.body,
            "Inspect every endpoint.\nReport issues with file:line."
        );
        assert_eq!(parsed.scope, PromptScope::User);
    }

    #[test]
    fn reads_plain_markdown_without_frontmatter() {
        let parsed = parse_markdown("quick".into(), "Just run tests.\n", PromptScope::Project);
        assert_eq!(parsed.name, "quick");
        assert_eq!(parsed.description, "");
        assert_eq!(parsed.body, "Just run tests.");
    }
}

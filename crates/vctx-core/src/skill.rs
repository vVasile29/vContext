//! Skills and structure files (DESIGN.md §9) — pure parsing rules.
//!
//! * A **skill** is a markdown file under `/.skills/` whose frontmatter
//!   (`---` delimited `key: value` block) carries `name` and `description`.
//!   Agents discover them through MCP `list_skills` / `get_skill`.
//! * A **structure file** is `.context.md` inside a folder: its content is
//!   guidance for anything reading or writing in that folder. Lookup is the
//!   root-to-leaf chain, concatenated — one rule, no special storage.

/// Repository folder holding published skills.
pub const SKILLS_DIR: &str = ".skills";
/// Per-folder instruction file.
pub const CONTEXT_FILE: &str = ".context.md";

/// Parsed skill header. Unknown frontmatter keys are ignored, missing ones
/// fall back to the file name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillMeta {
    pub name: String,
    pub description: String,
}

/// Split an optional leading frontmatter block from markdown bodies.
/// Returns (key, value) pairs in file order plus the body after the block.
/// Tolerant by design: a file with no `---` opener is all body.
pub fn parse_frontmatter(md: &str) -> (Vec<(String, String)>, &str) {
    let Some(rest) = md
        .strip_prefix("---\n")
        .or_else(|| md.strip_prefix("---\r\n"))
    else {
        return (Vec::new(), md);
    };
    let mut meta = Vec::new();
    let mut pos = 0usize;
    loop {
        if pos > rest.len() {
            break;
        }
        let end = rest[pos..]
            .find('\n')
            .map(|i| pos + i)
            .unwrap_or(rest.len());
        let line_raw = &rest[pos..end];
        let line = line_raw.strip_suffix('\r').unwrap_or(line_raw);
        if line == "---" {
            return (meta, &rest[end + 1..]);
        }
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(v);
            meta.push((k.trim().to_string(), v.to_string()));
        }
        pos = end + 1;
    }
    // No closing fence: not frontmatter, treat whole file as body.
    (Vec::new(), md)
}

/// Skill metadata from a file: frontmatter wins, file stem is the fallback.
pub fn skill_meta(file_stem: &str, md: &str) -> SkillMeta {
    let (meta, _) = parse_frontmatter(md);
    let get = |k: &str| {
        meta.iter()
            .find(|(mk, _)| mk == k)
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
    };
    SkillMeta {
        name: get("name").unwrap_or_else(|| file_stem.to_string()),
        description: get("description").unwrap_or_default(),
    }
}

/// The structure-file lookup: which node paths a read of `path` should have
/// injected, outermost first (workspace root's `.context.md` … the file's
/// own folder). `path` is a file path like `guides/deploy.md`. The root
/// `.context.md` always leads — it speaks for the whole repository.
pub fn context_chain(path: &str) -> Vec<String> {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return Vec::new();
    }
    let mut out = vec![CONTEXT_FILE.to_string()];
    // Folders only: drop the file's own name from the ancestor walk.
    for i in 0..segs.len().saturating_sub(1) {
        let folder = segs[..=i].join("/");
        out.push(format!("{folder}/{CONTEXT_FILE}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_splits_meta_and_body() {
        let md = "---\nname: deploy\ndescription: \"Ship it\"\n---\n# Body\n";
        let (meta, body) = parse_frontmatter(md);
        assert_eq!(meta[0].0, "name");
        assert_eq!(meta[1].1, "Ship it");
        assert_eq!(body, "# Body\n");
    }

    #[test]
    fn no_frontmatter_is_all_body() {
        let md = "# Just a doc\n---\nnot frontmatter\n";
        let (meta, body) = parse_frontmatter(md);
        assert!(meta.is_empty());
        assert_eq!(body, md);
    }

    #[test]
    fn skill_meta_falls_back_to_stem() {
        let m = skill_meta("oncall", "---\nname: \n---\nx");
        assert_eq!(m.name, "oncall");
    }

    #[test]
    fn context_chain_is_root_to_parent_folder() {
        assert_eq!(
            context_chain("guides/deep/deploy.md"),
            vec![
                ".context.md",
                "guides/.context.md",
                "guides/deep/.context.md"
            ]
        );
        // Even a root-level file inherits the repository-wide instructions.
        assert_eq!(context_chain("deploy.md"), vec![".context.md"]);
        assert!(context_chain("").is_empty());
    }
}

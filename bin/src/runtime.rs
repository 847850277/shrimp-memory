use std::{
    env, fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde_json::json;

use crate::models::{AntigravityHookPayload, HookPayload};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectResolution {
    pub(crate) project: Option<String>,
    pub(crate) source: &'static str,
    pub(crate) worktree_dir: Option<String>,
    pub(crate) git_repo_root: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OrchestrationLineage {
    pub(crate) parent_conversation_id: Option<String>,
    pub(crate) root_conversation_id: Option<String>,
    pub(crate) agent_name: Option<String>,
    pub(crate) caller_context: Option<String>,
    pub(crate) codex_mcp_job_id: Option<String>,
    pub(crate) source: &'static str,
}

pub(crate) fn read_stdin() -> Result<String> {
    let mut input = String::new();
    io::stdin()
        .read_to_string(&mut input)
        .context("failed to read stdin")?;
    Ok(input)
}

pub(crate) fn parse_payload(raw_input: &str) -> Result<HookPayload> {
    if raw_input.trim().is_empty() {
        return Ok(HookPayload::default());
    }
    serde_json::from_str(raw_input).context("failed to parse stop hook payload json")
}

pub(crate) fn parse_antigravity_payload(raw_input: &str) -> Result<AntigravityHookPayload> {
    if raw_input.trim().is_empty() {
        return Ok(AntigravityHookPayload::default());
    }
    serde_json::from_str(raw_input).context("failed to parse antigravity stop hook payload json")
}

pub(crate) fn safe_print_continue() -> Result<()> {
    println!("{}", json!({ "continue": true }));
    Ok(())
}

pub(crate) fn safe_print_antigravity_allow() -> Result<()> {
    println!("{}", json!({ "decision": "allow" }));
    Ok(())
}

pub(crate) fn append_log(message: &str) {
    append_log_to(&log_paths(), message);
}

pub(crate) fn append_antigravity_log(message: &str) {
    append_log_to(&antigravity_log_paths(), message);
}

fn append_log_to(paths: &[PathBuf], message: &str) {
    let line = format!("[{}] {message}\n", local_time_string());
    for path in paths {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut file| std::io::Write::write_all(&mut file, line.as_bytes()));
    }
}

pub(crate) fn state_path() -> PathBuf {
    home_dir().join(".codex/hook_state/prompt_run_record_state.json")
}

pub(crate) fn antigravity_state_path() -> PathBuf {
    home_dir().join(".gemini/antigravity/hook_state/prompt_run_record_state.json")
}

pub(crate) fn normalize_workspace_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed.strip_prefix("file://").unwrap_or(trimmed).trim();
    if stripped.is_empty() {
        None
    } else {
        Some(stripped.to_string())
    }
}

pub(crate) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn current_hostname() -> String {
    hostname::get()
        .ok()
        .and_then(|value| value.into_string().ok())
        .unwrap_or_else(|| "unknown".to_string())
}

pub(crate) fn resolve_project_from_cwd(cwd: Option<&str>) -> ProjectResolution {
    let env_project = env::var("SHRIMP_MEMORY_PROJECT").ok();
    resolve_project_from_cwd_with_env(cwd, env_project.as_deref())
}

pub(crate) fn resolve_project_from_cwd_with_env(
    cwd: Option<&str>,
    env_project: Option<&str>,
) -> ProjectResolution {
    let cleaned_cwd = cwd.and_then(normalize_workspace_path);
    let git_resolution = cleaned_cwd.as_deref().and_then(resolve_git_project_from_cwd);

    if let Some(project) = non_empty_owned(env_project) {
        return ProjectResolution {
            project: Some(project),
            source: "env",
            worktree_dir: git_resolution.as_ref().and_then(|res| res.worktree_dir.clone()),
            git_repo_root: git_resolution.as_ref().and_then(|res| res.git_repo_root.clone()),
        };
    }

    if let Some(resolution) = git_resolution {
        return resolution;
    }

    if let Some(cwd_str) = cleaned_cwd {
        let normalized = normalize_path(Path::new(&cwd_str));
        if let Some(project) = path_file_name(&normalized) {
            return ProjectResolution {
                project: Some(project),
                source: "cwd_basename",
                worktree_dir: None,
                git_repo_root: None,
            };
        }
    }

    ProjectResolution {
        project: None,
        source: "none",
        worktree_dir: None,
        git_repo_root: None,
    }
}

pub(crate) fn resolve_orchestration_lineage(
    payload: &HookPayload,
    cwd: Option<&str>,
) -> OrchestrationLineage {
    resolve_orchestration_lineage_with_env(payload, cwd, |key| env::var(key).ok())
}

pub(crate) fn resolve_orchestration_lineage_with_env<F>(
    payload: &HookPayload,
    cwd: Option<&str>,
    env_lookup: F,
) -> OrchestrationLineage
where
    F: Fn(&str) -> Option<String>,
{
    let effective_cwd = cwd.or(payload.cwd.as_deref());
    let inferred = effective_cwd.and_then(infer_antigravity_worktree_lineage);

    let mut from_payload = false;
    let mut from_env = false;
    let mut from_inferred = false;

    let mut resolve_field = |payload_val: Option<&str>,
                             env_keys: &[&str],
                             inferred_val: Option<String>|
     -> Option<String> {
        if let Some(value) = non_empty_owned(payload_val) {
            from_payload = true;
            return Some(value);
        }
        for key in env_keys {
            if let Some(value) = env_lookup(key).as_deref().and_then(|v| non_empty_owned(Some(v))) {
                from_env = true;
                return Some(value);
            }
        }
        if let Some(value) = inferred_val.as_deref().and_then(|v| non_empty_owned(Some(v))) {
            from_inferred = true;
            return Some(value);
        }
        None
    };

    let parent_conversation_id = resolve_field(
        payload.parent_conversation_id.as_deref(),
        &[
            "SHRIMP_MEMORY_PARENT_CONVERSATION_ID",
            "AGY_PARENT_CONVERSATION_ID",
        ],
        None,
    );
    let root_conversation_id = resolve_field(
        payload.root_conversation_id.as_deref(),
        &[
            "SHRIMP_MEMORY_ROOT_CONVERSATION_ID",
            "AGY_ROOT_CONVERSATION_ID",
        ],
        inferred.as_ref().map(|item| item.root_conversation_id.clone()),
    );
    let agent_name = resolve_field(
        payload.agent_name.as_deref(),
        &["SHRIMP_MEMORY_AGENT_NAME", "AGY_AGENT_NAME"],
        inferred.as_ref().map(|item| item.agent_name.clone()),
    );
    let caller_context = resolve_field(
        payload.caller_context.as_deref(),
        &["SHRIMP_MEMORY_CALLER_CONTEXT"],
        inferred.as_ref().map(|item| item.caller_context.to_string()),
    );
    let codex_mcp_job_id = resolve_field(
        payload.codex_mcp_job_id.as_deref(),
        &["SHRIMP_MEMORY_CODEX_MCP_JOB_ID", "CODEX_MCP_JOB_ID"],
        None,
    );

    let source = if from_payload {
        "payload"
    } else if from_env {
        "env"
    } else if from_inferred {
        "worktree_path_inferred"
    } else {
        "none"
    };

    OrchestrationLineage {
        parent_conversation_id,
        root_conversation_id,
        agent_name,
        caller_context,
        codex_mcp_job_id,
        source,
    }
}

pub(crate) struct InferredWorktreeLineage {
    pub(crate) root_conversation_id: String,
    pub(crate) agent_name: String,
    pub(crate) caller_context: &'static str,
}

pub(crate) fn infer_antigravity_worktree_lineage(cwd: &str) -> Option<InferredWorktreeLineage> {
    let cleaned = normalize_workspace_path(cwd)?;
    let normalized = normalize_path(Path::new(&cleaned));
    let segments = normalized
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>();

    for idx in 0..segments.len() {
        if segments[idx] != ".gemini" {
            continue;
        }
        let Some(&product) = segments.get(idx + 1) else {
            continue;
        };
        if !matches!(
            product,
            "antigravity" | "antigravity-cli" | "antigravity-ide"
        ) {
            continue;
        }
        if segments.get(idx + 2).copied() != Some("worktrees") {
            continue;
        }
        let Some(&root_uuid) = segments.get(idx + 3) else {
            continue;
        };
        if !is_uuid_like(root_uuid) {
            continue;
        }
        let Some(&subagent_dir) = segments.get(idx + 4) else {
            continue;
        };
        let subagent_dir = subagent_dir.trim();
        if subagent_dir.is_empty() {
            continue;
        }
        return Some(InferredWorktreeLineage {
            root_conversation_id: root_uuid.to_string(),
            agent_name: subagent_dir.to_string(),
            caller_context: "antigravity_subagent_worktree",
        });
    }

    None
}

fn is_uuid_like(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if *b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn resolve_git_project_from_cwd(cwd: &str) -> Option<ProjectResolution> {
    let normalized_cwd = normalize_path(Path::new(cwd));
    for ancestor in normalized_cwd.ancestors() {
        let dot_git = ancestor.join(".git");
        let Ok(metadata) = fs::metadata(&dot_git) else {
            continue;
        };
        if metadata.is_file() {
            return resolve_worktree_from_dot_git_file(ancestor, &dot_git);
        }
        if metadata.is_dir() {
            let project = path_file_name(ancestor)?;
            return Some(ProjectResolution {
                project: Some(project),
                source: "git_repo_root",
                worktree_dir: None,
                git_repo_root: Some(path_to_string(ancestor)),
            });
        }
    }
    None
}

fn resolve_worktree_from_dot_git_file(
    ancestor: &Path,
    dot_git: &Path,
) -> Option<ProjectResolution> {
    let content = fs::read_to_string(dot_git).ok()?;
    let raw_gitdir = parse_gitdir_line(&content)?;
    let gitdir_path = normalize_path(&ancestor.join(raw_gitdir));
    if let Some(common_git_dir) = resolve_common_git_dir(&gitdir_path) {
        let (project, git_repo_root) =
            if common_git_dir.file_name().and_then(|name| name.to_str()) == Some(".git") {
                let common_parent = common_git_dir.parent()?;
                (path_file_name(common_parent)?, path_to_string(common_parent))
            } else {
                let raw_name = path_file_name(&common_git_dir)?;
                let project = raw_name
                    .strip_suffix(".git")
                    .filter(|stripped| !stripped.is_empty())
                    .unwrap_or(&raw_name)
                    .to_string();
                (project, path_to_string(&common_git_dir))
            };
        return Some(ProjectResolution {
            project: Some(project),
            source: "git_worktree_commondir",
            worktree_dir: Some(path_to_string(ancestor)),
            git_repo_root: Some(git_repo_root),
        });
    }

    // Valid `.git` file pointing to a non-worktree gitdir (for example, a git
    // submodule `../.git/modules/<name>` or `--separate-git-dir`): treat the
    // directory containing `.git` as the repository root rather than falling
    // back to a nested subdirectory basename.
    let project = path_file_name(ancestor)?;
    Some(ProjectResolution {
        project: Some(project),
        source: "git_repo_root",
        worktree_dir: None,
        git_repo_root: Some(path_to_string(ancestor)),
    })
}

fn parse_gitdir_line(content: &str) -> Option<&str> {
    const PREFIX: &str = "gitdir:";
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.len() >= PREFIX.len() && trimmed[..PREFIX.len()].eq_ignore_ascii_case(PREFIX) {
            let value = trimmed[PREFIX.len()..].trim();
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

fn resolve_common_git_dir(gitdir: &Path) -> Option<PathBuf> {
    if let Ok(raw_commondir) = fs::read_to_string(gitdir.join("commondir")) {
        let trimmed = raw_commondir.trim();
        if !trimmed.is_empty() {
            let candidate = normalize_path(&gitdir.join(trimmed));
            if path_file_name(&candidate).is_some() {
                return Some(candidate);
            }
        }
    }

    extract_dot_git_from_worktree_gitdir(gitdir)
}

fn extract_dot_git_from_worktree_gitdir(gitdir: &Path) -> Option<PathBuf> {
    let normalized = normalize_path(gitdir);
    let components = normalized.components().collect::<Vec<_>>();
    for idx in (0..components.len()).rev() {
        let is_git_dir = matches!(
            components[idx],
            Component::Normal(part)
                if part.to_str().is_some_and(|name| name == ".git" || name.ends_with(".git"))
        );
        let is_worktrees = matches!(
            components.get(idx + 1),
            Some(Component::Normal(part)) if *part == "worktrees"
        );
        let has_worktree_name = matches!(
            components.get(idx + 2),
            Some(Component::Normal(part)) if !part.is_empty()
        );
        if is_git_dir && is_worktrees && has_worktree_name {
            let mut common = PathBuf::new();
            for component in &components[..=idx] {
                common.push(component.as_os_str());
            }
            return Some(common);
        }
    }
    None
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    let mut has_root = false;

    for component in path.components() {
        match component {
            Component::Prefix(prefix) => {
                normalized.push(prefix.as_os_str());
            }
            Component::RootDir => {
                has_root = true;
                normalized.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => match normalized.components().next_back() {
                Some(Component::Normal(_)) => {
                    normalized.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                _ if !has_root => {
                    normalized.push(component.as_os_str());
                }
                _ => {}
            },
            Component::Normal(part) => {
                normalized.push(part);
            }
        }
    }

    if normalized.as_os_str().is_empty() && !path.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        normalized
    }
}

fn path_file_name(path: &Path) -> Option<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn non_empty_owned(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn log_paths() -> [PathBuf; 2] {
    [
        home_dir().join(".codex/log/stop_record_prompt_run.log"),
        PathBuf::from("/tmp/codex_stop_record_prompt_run.log"),
    ]
}

fn antigravity_log_paths() -> [PathBuf; 2] {
    [
        home_dir().join(".gemini/antigravity/log/stop_record_prompt_run.log"),
        PathBuf::from("/tmp/antigravity_stop_record_prompt_run.log"),
    ]
}

fn home_dir() -> PathBuf {
    PathBuf::from(env::var("HOME").unwrap_or_else(|_| ".".to_string()))
}

fn local_time_string() -> String {
    let offset = chrono::FixedOffset::east_opt(8 * 60 * 60).expect("valid east-8 offset");
    chrono::Utc::now()
        .with_timezone(&offset)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        fs,
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use super::{
        parse_payload, resolve_orchestration_lineage_with_env, resolve_project_from_cwd_with_env,
        OrchestrationLineage, ProjectResolution,
    };
    use crate::models::HookPayload;

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "shrimp-memory-runtime-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn resolves_project_from_env_override_first() {
        let root = temp_dir("env-override");
        let repo = root.join("actual-repo");
        fs::create_dir_all(repo.join(".git")).unwrap();

        let res = resolve_project_from_cwd_with_env(repo.to_str(), Some("  custom-project  "));

        assert_eq!(res.project.as_deref(), Some("custom-project"));
        assert_eq!(res.source, "env");
        assert_eq!(res.worktree_dir, None);
        assert_eq!(res.git_repo_root.as_deref(), repo.to_str());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn resolves_project_from_git_worktree_commondir() {
        let root = temp_dir("worktree-commondir");
        let repo = root.join("shrimp-memory-rs");
        let git_wt_meta = repo.join(".git").join("worktrees").join("demo-worker");
        fs::create_dir_all(&git_wt_meta).unwrap();
        fs::write(git_wt_meta.join("commondir"), "../..\n").unwrap();

        let worktree = root
            .join(".gemini")
            .join("antigravity-cli")
            .join("worktrees")
            .join("11111111-1111-4111-8111-111111111111")
            .join("demo-worker");
        let nested_cwd = worktree.join("bin").join("src");
        fs::create_dir_all(&nested_cwd).unwrap();
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", git_wt_meta.display()),
        )
        .unwrap();

        let res = resolve_project_from_cwd_with_env(nested_cwd.to_str(), None);

        assert_eq!(
            res,
            ProjectResolution {
                project: Some("shrimp-memory-rs".to_string()),
                source: "git_worktree_commondir",
                worktree_dir: Some(worktree.to_string_lossy().into_owned()),
                git_repo_root: Some(repo.to_string_lossy().into_owned()),
            }
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn resolves_project_from_relative_gitdir_without_commondir_file() {
        let root = temp_dir("worktree-fallback");
        let worktree = root.join("wt-dir").join("agent-1");
        fs::create_dir_all(&worktree).unwrap();
        // Deliberately point at a non-existent gitdir path containing /.git/worktrees/<name>
        // and no commondir file on disk.
        fs::write(
            worktree.join(".git"),
            "gitdir: ../../main-project/.git/worktrees/agent-1\n",
        )
        .unwrap();

        let res = resolve_project_from_cwd_with_env(worktree.to_str(), None);

        assert_eq!(
            res,
            ProjectResolution {
                project: Some("main-project".to_string()),
                source: "git_worktree_commondir",
                worktree_dir: Some(worktree.to_string_lossy().into_owned()),
                git_repo_root: Some(root.join("main-project").to_string_lossy().into_owned()),
            }
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn resolves_project_from_git_repo_root_and_falls_back_to_cwd_basename() {
        let root = temp_dir("git-repo-and-fallback");
        let repo = root.join("my-service");
        let subdir = repo.join("crates").join("api");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&subdir).unwrap();

        let repo_res = resolve_project_from_cwd_with_env(subdir.to_str(), None);
        assert_eq!(
            repo_res,
            ProjectResolution {
                project: Some("my-service".to_string()),
                source: "git_repo_root",
                worktree_dir: None,
                git_repo_root: Some(repo.to_string_lossy().into_owned()),
            }
        );

        let plain = root.join("plain-folder");
        fs::create_dir_all(&plain).unwrap();
        let plain_res = resolve_project_from_cwd_with_env(plain.to_str(), None);
        assert_eq!(
            plain_res,
            ProjectResolution {
                project: Some("plain-folder".to_string()),
                source: "cwd_basename",
                worktree_dir: None,
                git_repo_root: None,
            }
        );

        let empty_res = resolve_project_from_cwd_with_env(Some("   "), None);
        assert_eq!(
            empty_res,
            ProjectResolution {
                project: None,
                source: "none",
                worktree_dir: None,
                git_repo_root: None,
            }
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn resolves_project_from_bare_repo_worktree_and_submodule_dot_git_file() {
        let root = temp_dir("bare-worktree-and-submodule");

        // 1. Bare repo worktree: commondir points to `/.../shrimp-memory-rs.git`
        let bare_repo = root.join("repos").join("shrimp-memory-rs.git");
        let bare_wt_gitdir = bare_repo.join("worktrees").join("wt-feature");
        let bare_wt = root.join("wt-feature");
        let bare_wt_nested = bare_wt.join("bin").join("src");
        fs::create_dir_all(&bare_wt_gitdir).unwrap();
        fs::create_dir_all(&bare_wt_nested).unwrap();
        fs::write(bare_wt_gitdir.join("commondir"), "../..\n").unwrap();
        fs::write(
            bare_wt.join(".git"),
            format!("gitdir: {}\n", bare_wt_gitdir.display()),
        )
        .unwrap();

        let bare_res = resolve_project_from_cwd_with_env(bare_wt_nested.to_str(), None);
        assert_eq!(
            bare_res,
            ProjectResolution {
                project: Some("shrimp-memory-rs".to_string()),
                source: "git_worktree_commondir",
                worktree_dir: Some(bare_wt.to_string_lossy().into_owned()),
                git_repo_root: Some(bare_repo.to_string_lossy().into_owned()),
            }
        );

        // 2. Submodule / --separate-git-dir: `.git` file points to `../.git/modules/submod`
        let parent_repo = root.join("monorepo");
        let submod = parent_repo.join("submod");
        let submod_nested = submod.join("src");
        let submod_gitdir = parent_repo.join(".git").join("modules").join("submod");
        fs::create_dir_all(&submod_gitdir).unwrap();
        fs::create_dir_all(&submod_nested).unwrap();
        fs::write(submod.join(".git"), "gitdir: ../.git/modules/submod\n").unwrap();

        let submod_res = resolve_project_from_cwd_with_env(submod_nested.to_str(), None);
        assert_eq!(
            submod_res,
            ProjectResolution {
                project: Some("submod".to_string()),
                source: "git_repo_root",
                worktree_dir: None,
                git_repo_root: Some(submod.to_string_lossy().into_owned()),
            }
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn infers_antigravity_orchestration_lineage_from_worktree_path() {
        let payload = HookPayload::default();
        let cwd = "/home/demo/.gemini/antigravity-cli/worktrees/11111111-1111-4111-8111-111111111111/demo-worker-12345678/bin";

        let lineage = resolve_orchestration_lineage_with_env(&payload, Some(cwd), |_| None);

        assert_eq!(
            lineage,
            OrchestrationLineage {
                parent_conversation_id: None,
                root_conversation_id: Some("11111111-1111-4111-8111-111111111111".to_string()),
                agent_name: Some("demo-worker-12345678".to_string()),
                caller_context: Some("antigravity_subagent_worktree".to_string()),
                codex_mcp_job_id: None,
                source: "worktree_path_inferred",
            }
        );

        // Non-UUID folder must not trigger inference.
        let non_uuid = "/home/demo/.gemini/antigravity/worktrees/not-a-uuid/agent-a";
        let none_lineage =
            resolve_orchestration_lineage_with_env(&payload, Some(non_uuid), |_| None);
        assert_eq!(none_lineage.source, "none");
        assert_eq!(none_lineage.root_conversation_id, None);

        // Plain `.gemini/antigravity/worktrees` product dir is also supported.
        let agy_cwd =
            "/home/demo/.gemini/antigravity/worktrees/aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee/helper";
        let agy_lineage =
            resolve_orchestration_lineage_with_env(&payload, Some(agy_cwd), |_| None);
        assert_eq!(agy_lineage.source, "worktree_path_inferred");
        assert_eq!(
            agy_lineage.root_conversation_id.as_deref(),
            Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee")
        );
        assert_eq!(agy_lineage.agent_name.as_deref(), Some("helper"));
        assert_eq!(
            agy_lineage.caller_context.as_deref(),
            Some("antigravity_subagent_worktree")
        );
    }

    #[test]
    fn orchestration_lineage_prefers_shrimp_env_over_agy_env() {
        let payload = HookPayload::default();
        let env_map: HashMap<&str, &str> = HashMap::from([
            ("SHRIMP_MEMORY_PARENT_CONVERSATION_ID", "shrimp-parent"),
            ("AGY_PARENT_CONVERSATION_ID", "agy-parent"),
            ("SHRIMP_MEMORY_ROOT_CONVERSATION_ID", "shrimp-root"),
            ("AGY_ROOT_CONVERSATION_ID", "agy-root"),
            ("SHRIMP_MEMORY_AGENT_NAME", "shrimp-agent"),
            ("AGY_AGENT_NAME", "agy-agent"),
            ("SHRIMP_MEMORY_CALLER_CONTEXT", "shrimp-caller"),
            ("SHRIMP_MEMORY_CODEX_MCP_JOB_ID", "shrimp-job"),
            ("CODEX_MCP_JOB_ID", "codex-job"),
        ]);

        let lineage = resolve_orchestration_lineage_with_env(&payload, None, |key| {
            env_map.get(key).map(|v| (*v).to_string())
        });
        assert_eq!(
            lineage,
            OrchestrationLineage {
                parent_conversation_id: Some("shrimp-parent".to_string()),
                root_conversation_id: Some("shrimp-root".to_string()),
                agent_name: Some("shrimp-agent".to_string()),
                caller_context: Some("shrimp-caller".to_string()),
                codex_mcp_job_id: Some("shrimp-job".to_string()),
                source: "env",
            }
        );
    }

    #[test]
    fn orchestration_lineage_prefers_payload_then_env_then_worktree() {
        let worktree_cwd = "/home/demo/.gemini/antigravity-ide/worktrees/11111111-1111-4111-8111-111111111111/worker-1";
        let env_map: HashMap<&str, &str> = HashMap::from([
            ("AGY_PARENT_CONVERSATION_ID", "parent-from-env"),
            ("AGY_ROOT_CONVERSATION_ID", "root-from-env"),
            ("AGY_AGENT_NAME", "agent-from-env"),
            ("CODEX_MCP_JOB_ID", "job-from-env"),
        ]);

        let empty_payload = HookPayload::default();
        let env_lineage = resolve_orchestration_lineage_with_env(
            &empty_payload,
            Some(worktree_cwd),
            |key| env_map.get(key).map(|v| (*v).to_string()),
        );
        assert_eq!(env_lineage.source, "env");
        assert_eq!(
            env_lineage.parent_conversation_id.as_deref(),
            Some("parent-from-env")
        );
        assert_eq!(
            env_lineage.root_conversation_id.as_deref(),
            Some("root-from-env")
        );
        assert_eq!(env_lineage.agent_name.as_deref(), Some("agent-from-env"));
        assert_eq!(
            env_lineage.caller_context.as_deref(),
            Some("antigravity_subagent_worktree")
        );
        assert_eq!(env_lineage.codex_mcp_job_id.as_deref(), Some("job-from-env"));

        let payload = parse_payload(
            r#"{
                "session_id": "sess-1",
                "parent_conversation_id": "parent-from-payload",
                "root_conversation_id": "root-from-payload",
                "agent_name": "agent-from-payload",
                "caller_context": "codex_mcp_tool",
                "codex_mcp_job_id": "job-from-payload"
            }"#,
        )
        .unwrap();
        let payload_lineage =
            resolve_orchestration_lineage_with_env(&payload, Some(worktree_cwd), |key| {
                env_map.get(key).map(|v| (*v).to_string())
            });
        assert_eq!(
            payload_lineage,
            OrchestrationLineage {
                parent_conversation_id: Some("parent-from-payload".to_string()),
                root_conversation_id: Some("root-from-payload".to_string()),
                agent_name: Some("agent-from-payload".to_string()),
                caller_context: Some("codex_mcp_tool".to_string()),
                codex_mcp_job_id: Some("job-from-payload".to_string()),
                source: "payload",
            }
        );
    }
}

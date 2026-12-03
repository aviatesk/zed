//! Keeps the LSP bridge from reading or changing what the agent couldn't with its own
//! tools, or what the user keeps from Zed's own agent. The agent's own tools are confined
//! to the workspace, which is the worktrees the user opened, so the bridge is too.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_permissions::{
    ResolvedProjectPath, canonicalize_visible_worktree_roots, canonicalize_with_ancestors,
    normalize_path, resolve_project_path, sensitive_settings_kind,
};
use agent_settings::{AgentSettings, ToolPermissions};
use fs::Fs;
use gpui::{App, AsyncApp, Entity};
use language::Location;
use project::{Project, ProjectPath, WorktreeId, WorktreeSettings};
use settings::{Settings as _, SettingsLocation, ToolPermissionMode};
use util::paths::PathStyle;
use util::rel_path::RelPath;

/// The tool of Zed's own agent whose `tool_permissions` rules also govern the bridge's reads.
const READ_TOOL: &str = "read_file";
/// The tool of Zed's own agent whose `tool_permissions` rules also govern the bridge's edits.
const EDIT_TOOL: &str = "edit_file";

/// The workspace, as the bridge's checks see it.
pub(crate) struct Workspace {
    fs: Arc<dyn Fs>,
    is_local: bool,
    roots: Vec<(WorktreeId, PathBuf)>,
}

/// A path the agent named, found in the workspace.
pub(crate) struct WorkspacePath {
    /// The path as the agent named it.
    pub(crate) named: String,
    /// The path to hand to a tool, which names the same file as `project_path`.
    pub(crate) path: String,
    pub(crate) project_path: ProjectPath,
    abs_path: PathBuf,
    /// The spellings of the path that `tool_permissions` patterns are matched against.
    spellings: Vec<String>,
    /// Where the path is in the workspace, both as named and as it is on disk, for
    /// matching `private_files` and `file_scan_exclusions`.
    locations: Vec<ProjectPath>,
}

impl Workspace {
    pub(crate) async fn new(project: &Entity<Project>, cx: &mut AsyncApp) -> Self {
        let (fs, is_local) =
            project.read_with(cx, |project, _| (project.fs().clone(), project.is_local()));
        // This machine's filesystem can't resolve a remote project's paths, so those are
        // left as they are.
        let roots = if is_local {
            canonicalize_visible_worktree_roots(project, &fs, cx).await
        } else {
            project.read_with(cx, |project, cx| {
                project
                    .visible_worktrees(cx)
                    .map(|worktree| {
                        let worktree = worktree.read(cx);
                        (worktree.id(), worktree.abs_path().to_path_buf())
                    })
                    .collect()
            })
        };
        Self {
            fs,
            is_local,
            roots,
        }
    }

    fn root_paths(&self) -> Vec<PathBuf> {
        self.roots.iter().map(|(_, root)| root.clone()).collect()
    }

    /// Finds `named` in the workspace, following `~`, `..` and symlinks. Refuses a path
    /// that isn't in the workspace or leads out of it through a symlink.
    async fn resolve(
        &self,
        project: &Entity<Project>,
        named: &str,
        cx: &mut AsyncApp,
    ) -> Result<WorkspacePath, String> {
        let expanded = expand_tilde(named);
        let root_paths = self.root_paths();
        let found = project.read_with(cx, |project, cx| {
            let resolved = resolve_project_path(project, &expanded, &root_paths, cx).ok()?;
            Some(match resolved {
                ResolvedProjectPath::Safe(project_path) => {
                    let worktree = project.worktree_for_id(project_path.worktree_id, cx)?;
                    let worktree = worktree.read(cx);
                    Ok((
                        worktree.absolutize(&project_path.path),
                        worktree.abs_path(),
                        worktree.root_name().into_arc(),
                        project.path_style(cx),
                        project_path,
                    ))
                }
                ResolvedProjectPath::SymlinkEscape { .. } => Err(()),
            })
        });
        let (abs_path, worktree_abs_path, root_name, path_style, project_path) = match found {
            None => return Err(format!("`{named}` is outside the workspace.")),
            Some(Err(())) => return Err(leads_outside(named)),
            Some(Ok(found)) => found,
        };

        let mut on_disk = None;
        let mut case_insensitive = false;
        if self.is_local {
            // The worktree snapshot can lag behind the filesystem, and doesn't know the
            // on-disk spelling of a path named in another case on a case-insensitive
            // filesystem, so the filesystem has the last word.
            let canonical = canonicalize_with_ancestors(&abs_path, self.fs.as_ref())
                .await
                .ok_or_else(|| format!("Couldn't resolve `{named}`."))?;
            let (worktree_id, relative) = self
                .roots
                .iter()
                .filter(|(_, root)| canonical.starts_with(root))
                .max_by_key(|(_, root)| root.components().count())
                .and_then(|(worktree_id, root)| {
                    let relative = canonical.strip_prefix(root).ok()?;
                    let relative = RelPath::new(relative, path_style).ok()?.into_arc();
                    Some((*worktree_id, relative))
                })
                .ok_or_else(|| leads_outside(named))?;
            on_disk = Some((
                canonical,
                ProjectPath {
                    worktree_id,
                    path: relative,
                },
            ));
            case_insensitive = !self.fs.is_path_case_sensitive(&worktree_abs_path);
        }

        let path = if expanded.as_os_str() == named {
            named.to_string()
        } else {
            abs_path.to_string_lossy().into_owned()
        };
        Ok(WorkspacePath::new(
            named,
            path,
            project_path,
            abs_path,
            &root_name,
            path_style,
            on_disk,
            case_insensitive,
        ))
    }

    /// Refuses a path the agent couldn't read itself, or that the user keeps from agents.
    pub(crate) async fn readable(
        &self,
        project: &Entity<Project>,
        named: &str,
        cx: &mut AsyncApp,
    ) -> Result<WorkspacePath, String> {
        let path = self.resolve(project, named, cx).await.map_err(|error| {
            format!("{error} Use your own tools for files outside the workspace.")
        })?;
        cx.update(|cx| check_read(&path, cx))?;
        Ok(path)
    }

    /// Refuses a path the agent couldn't change itself, or that the user keeps Zed's own
    /// agent from changing without asking.
    pub(crate) async fn editable(
        &self,
        project: &Entity<Project>,
        named: &str,
        cx: &mut AsyncApp,
    ) -> Result<WorkspacePath, String> {
        let path = self.resolve(project, named, cx).await?;
        cx.update(|cx| check_read(&path, cx))?;
        if sensitive_settings_kind(&path.abs_path, &self.root_paths(), self.fs.as_ref())
            .await
            .is_some()
        {
            return Err(format!(
                "`{named}` is part of Zed's settings or agent skills, which the bridge doesn't change."
            ));
        }
        cx.update(|cx| check_tool_rules(EDIT_TOOL, &path, true, cx))?;
        Ok(path)
    }

    /// Refuses an edit unless every one of `abs_paths` may be changed.
    pub(crate) async fn check_edits(
        &self,
        project: &Entity<Project>,
        abs_paths: &[PathBuf],
        cx: &mut AsyncApp,
    ) -> Result<(), String> {
        let mut refusals = Vec::new();
        for abs_path in abs_paths {
            if let Err(refusal) = self
                .editable(project, &abs_path.to_string_lossy(), cx)
                .await
            {
                refusals.push(refusal);
            }
        }
        if refusals.is_empty() {
            Ok(())
        } else {
            Err(refusals.join(" "))
        }
    }
}

impl WorkspacePath {
    #[allow(clippy::too_many_arguments)]
    fn new(
        named: &str,
        path: String,
        project_path: ProjectPath,
        abs_path: PathBuf,
        root_name: &RelPath,
        path_style: PathStyle,
        on_disk: Option<(PathBuf, ProjectPath)>,
        case_insensitive: bool,
    ) -> Self {
        let relative = project_path.path.display(path_style).into_owned();
        let mut spellings = vec![
            named.to_string(),
            normalize_path(named),
            path.clone(),
            format!(
                "{}{}{relative}",
                root_name.display(path_style),
                path_style.primary_separator()
            ),
            relative,
            abs_path.to_string_lossy().into_owned(),
        ];
        let mut locations = vec![project_path.clone()];
        if let Some((canonical, location)) = on_disk {
            spellings.push(canonical.to_string_lossy().into_owned());
            spellings.push(location.path.display(path_style).into_owned());
            locations.push(location);
        }
        if case_insensitive {
            let lowercase_spellings = spellings
                .iter()
                .map(|spelling| spelling.to_lowercase())
                .collect::<Vec<_>>();
            spellings.extend(lowercase_spellings);
            let lowercase_locations = locations
                .iter()
                .filter_map(|location| {
                    let lowercase = location.path.as_unix_str().to_lowercase();
                    let path = RelPath::new(Path::new(&lowercase), PathStyle::Unix).ok()?;
                    Some(ProjectPath {
                        worktree_id: location.worktree_id,
                        path: path.into_arc(),
                    })
                })
                .collect::<Vec<_>>();
            locations.extend(lowercase_locations);
        }
        spellings.sort();
        spellings.dedup();
        locations.dedup();
        Self {
            named: named.to_string(),
            path,
            project_path,
            abs_path,
            spellings,
            locations,
        }
    }
}

fn leads_outside(named: &str) -> String {
    format!("`{named}` leads outside the workspace through a symlink.")
}

fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        util::paths::home_dir().join(rest)
    } else if path == "~" {
        util::paths::home_dir().clone()
    } else {
        PathBuf::from(path)
    }
}

fn check_read(path: &WorkspacePath, cx: &App) -> Result<(), String> {
    // A worktree's own settings replace the global lists rather than adding to them, so
    // both are consulted, as Zed's own `read_file` tool does.
    let global_settings = WorktreeSettings::get_global(cx);
    for location in &path.locations {
        let worktree_settings = WorktreeSettings::get(
            Some(SettingsLocation {
                worktree_id: location.worktree_id,
                path: &location.path,
            }),
            cx,
        );
        if global_settings.is_path_excluded(&location.path)
            || worktree_settings.is_path_excluded(&location.path)
        {
            return Err(format!(
                "`{}` matches the `file_scan_exclusions` setting, so the bridge doesn't touch it.",
                path.named
            ));
        }
        if global_settings.is_path_private(&location.path)
            || worktree_settings.is_path_private(&location.path)
        {
            return Err(format!(
                "`{}` matches the `private_files` setting, so the bridge doesn't touch it.",
                path.named
            ));
        }
    }
    check_tool_rules(READ_TOOL, path, false, cx)
}

fn check_tool_rules(
    tool_name: &str,
    path: &WorkspacePath,
    apply_defaults: bool,
    cx: &App,
) -> Result<(), String> {
    let permissions = &AgentSettings::get_global(cx).tool_permissions;
    decide_tool_rules(tool_name, &path.spellings, apply_defaults, permissions)
        .map_err(|reason| format!("`{}` {reason}", path.named))
}

/// Applies a tool's `tool_permissions` rules the way Zed's own agent does for a file in
/// the project, except that a path an `always_confirm` pattern matches is refused, since
/// the bridge has no thread to ask in. A `confirm` default doesn't stop an edit, as it
/// doesn't stop Zed's own agent from editing a file in the project. Without
/// `apply_defaults`, only the patterns that refuse a path count, which is how the bridge
/// treats `read_file`, a tool Zed's own agent never asks permission for.
fn decide_tool_rules(
    tool_name: &str,
    spellings: &[String],
    apply_defaults: bool,
    permissions: &ToolPermissions,
) -> Result<(), String> {
    let Some(rules) = permissions.tools.get(tool_name) else {
        if apply_defaults && matches!(permissions.default, ToolPermissionMode::Deny) {
            return Err(format!(
                "can't be changed: `agent.tool_permissions` denies tools by default and has no rules for `{tool_name}`."
            ));
        }
        return Ok(());
    };
    if !rules.invalid_patterns.is_empty() {
        return Err(format!(
            "can't be used: some `{tool_name}` patterns in `agent.tool_permissions` don't compile."
        ));
    }
    let matches = |patterns: &[agent_settings::CompiledRegex]| {
        spellings
            .iter()
            .any(|spelling| patterns.iter().any(|pattern| pattern.is_match(spelling)))
    };
    if matches(&rules.always_deny) {
        return Err(format!(
            "is blocked by an `always_deny` rule for `{tool_name}` in `agent.tool_permissions`."
        ));
    }
    if matches(&rules.always_confirm) {
        return Err(format!(
            "matches an `always_confirm` rule for `{tool_name}` in `agent.tool_permissions`, and the bridge can't ask for confirmation."
        ));
    }
    if !apply_defaults {
        return Ok(());
    }
    let all_allowed = spellings.iter().all(|spelling| {
        rules
            .always_allow
            .iter()
            .any(|pattern| pattern.is_match(spelling))
    });
    if !all_allowed
        && matches!(
            rules.default.unwrap_or(permissions.default),
            ToolPermissionMode::Deny
        )
    {
        return Err(format!(
            "can't be changed: `{tool_name}` is denied in `agent.tool_permissions`."
        ));
    }
    Ok(())
}

/// Why the code at a reference isn't shown, if it isn't: it's outside the workspace, or
/// the bridge wouldn't read its file.
pub(crate) fn withhold_code(fs: &dyn Fs, location: &Location, cx: &App) -> Option<&'static str> {
    const OUTSIDE: &str = "outside the workspace";
    let Some(file) = project::File::from_dyn(location.buffer.read(cx).file()) else {
        return Some(OUTSIDE);
    };
    let worktree = file.worktree.read(cx);
    if !worktree.is_visible()
        || worktree
            .entry_for_path(&file.path)
            .is_some_and(|entry| entry.is_external)
    {
        return Some(OUTSIDE);
    }
    let path_style = worktree.path_style();
    let abs_path = worktree.absolutize(&file.path);
    let named = abs_path.to_string_lossy().into_owned();
    let path = WorkspacePath::new(
        &named,
        named.clone(),
        ProjectPath {
            worktree_id: worktree.id(),
            path: file.path.clone(),
        },
        abs_path,
        worktree.root_name(),
        path_style,
        None,
        file.is_local && !fs.is_path_case_sensitive(&worktree.abs_path()),
    );
    check_read(&path, cx)
        .err()
        .map(|_| "the bridge doesn't read this file")
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_settings::{CompiledRegex, InvalidRegexPattern, ToolRules};
    use fs::FakeFs;
    use gpui::TestAppContext;
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
        });
    }

    fn patterns(patterns: &[&str], case_sensitive: bool) -> Vec<CompiledRegex> {
        patterns
            .iter()
            .map(|pattern| CompiledRegex::new(pattern, case_sensitive).expect("valid pattern"))
            .collect()
    }

    fn set_tool_rules(tool_name: &str, rules: ToolRules, cx: &mut TestAppContext) {
        cx.update(|cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            settings
                .tool_permissions
                .tools
                .insert(tool_name.into(), rules);
            AgentSettings::override_global(settings, cx);
        });
    }

    /// A workspace with one visible worktree, `/root/ws`, next to a folder outside it and
    /// an invisible worktree, `/root/other`.
    async fn workspace(case_sensitive: bool, cx: &mut TestAppContext) -> Entity<Project> {
        let fs = FakeFs::new(cx.executor());
        fs.set_case_sensitive(case_sensitive);
        fs.insert_tree(
            path!("/root"),
            json!({
                "ws": {
                    "src": { "main.rs": "fn main() {}" },
                    "Cargo.toml": "[package]",
                    ".env": "SECRET=1",
                    ".zed": { "settings.json": "{}" },
                    ".git": { "config": "" },
                    ".husky": { "pre-commit": "" },
                    ".claude": { "settings.json": "{}" },
                },
                "outside": { "secret.txt": "secret" },
                "other": { "file.txt": "other" },
            }),
        )
        .await;
        for (link, target) in [
            ("link_out", "../outside"),
            ("link_env", ".env"),
            ("link_zed", ".zed"),
        ] {
            fs.create_symlink(&Path::new(path!("/root/ws")).join(link), target.into())
                .await
                .expect("create symlink");
        }
        let project = Project::test(fs, [path!("/root/ws").as_ref()], cx).await;
        project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path!("/root/other"), false, cx)
            })
            .await
            .expect("invisible worktree");
        cx.run_until_parked();
        project
    }

    async fn read(
        project: &Entity<Project>,
        named: &str,
        cx: &mut TestAppContext,
    ) -> Result<(), String> {
        let mut cx = cx.to_async();
        let workspace = Workspace::new(project, &mut cx).await;
        workspace.readable(project, named, &mut cx).await.map(drop)
    }

    async fn edit(
        project: &Entity<Project>,
        named: &str,
        cx: &mut TestAppContext,
    ) -> Result<(), String> {
        let mut cx = cx.to_async();
        let workspace = Workspace::new(project, &mut cx).await;
        workspace.editable(project, named, &mut cx).await.map(drop)
    }

    #[track_caller]
    fn assert_refused(result: Result<(), String>, reason: &str) {
        match result {
            Ok(()) => panic!("expected a refusal mentioning {reason:?}"),
            Err(error) => assert!(
                error.contains(reason),
                "{error:?} doesn't mention {reason:?}"
            ),
        }
    }

    #[gpui::test]
    async fn reads_stay_in_the_workspace(cx: &mut TestAppContext) {
        init_test(cx);
        let project = workspace(true, cx).await;

        for named in [
            "ws/src/main.rs",
            "src/main.rs",
            path!("/root/ws/src/main.rs"),
            "ws/src/../Cargo.toml",
            path!("/root/ws/src/../Cargo.toml"),
        ] {
            assert_eq!(read(&project, named, cx).await, Ok(()), "{named}");
        }

        for named in [
            path!("/root/outside/secret.txt"),
            "ws/../outside/secret.txt",
            path!("/root/ws/../outside/secret.txt"),
            // Zed adds invisible worktrees for files opened from elsewhere.
            path!("/root/other/file.txt"),
            "other/file.txt",
        ] {
            assert_refused(read(&project, named, cx).await, "outside the workspace");
        }
        assert_refused(
            read(&project, "ws/link_out/secret.txt", cx).await,
            "through a symlink",
        );
        assert_refused(
            read(&project, "ws/link_out/secret.txt", cx).await,
            "Use your own tools",
        );

        assert_refused(read(&project, "ws/.env", cx).await, "`private_files`");
        assert_refused(read(&project, "ws/link_env", cx).await, "`private_files`");
        assert_refused(
            read(&project, "ws/.git/config", cx).await,
            "`file_scan_exclusions`",
        );

        // On a case-sensitive filesystem, `.ENV` is another file, which isn't private.
        assert_eq!(read(&project, "ws/.ENV", cx).await, Ok(()));

        set_tool_rules(
            READ_TOOL,
            ToolRules {
                always_deny: patterns(&[r"(^|/)Cargo\.toml$"], false),
                ..ToolRules::default()
            },
            cx,
        );
        assert_refused(read(&project, "ws/Cargo.toml", cx).await, "`always_deny`");
    }

    #[gpui::test]
    async fn reads_follow_the_home_directory(cx: &mut TestAppContext) {
        init_test(cx);
        let home = util::paths::home_dir();
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            home,
            json!({
                "vault": { "note.md": "note" },
                "elsewhere.md": "elsewhere",
            }),
        )
        .await;
        let project = Project::test(fs, [home.join("vault").as_path()], cx).await;
        cx.run_until_parked();

        assert_eq!(read(&project, "~/vault/note.md", cx).await, Ok(()));
        assert_refused(
            read(&project, "~/elsewhere.md", cx).await,
            "outside the workspace",
        );
        assert_refused(
            read(&project, "~/vault/../elsewhere.md", cx).await,
            "outside the workspace",
        );
    }

    #[gpui::test]
    async fn case_insensitive_filesystems_cant_hide_paths(cx: &mut TestAppContext) {
        init_test(cx);
        let project = workspace(false, cx).await;

        assert_eq!(
            read(&project, path!("/root/ws/SRC/main.rs"), cx).await,
            Ok(())
        );
        assert_refused(read(&project, "ws/.ENV", cx).await, "`private_files`");
        assert_refused(
            read(&project, path!("/root/ws/.Env"), cx).await,
            "`private_files`",
        );
        assert_refused(
            edit(&project, "ws/.ZED/settings.json", cx).await,
            "Zed's settings",
        );

        set_tool_rules(
            EDIT_TOOL,
            ToolRules {
                always_deny: patterns(&[r"(^|/)\.husky/"], true),
                ..ToolRules::default()
            },
            cx,
        );
        assert_refused(
            edit(&project, "ws/.HUSKY/pre-commit", cx).await,
            "`always_deny`",
        );
    }

    #[gpui::test]
    async fn edits_follow_the_permissions_of_zeds_agent(cx: &mut TestAppContext) {
        init_test(cx);
        let project = workspace(true, cx).await;

        assert_eq!(edit(&project, "ws/src/main.rs", cx).await, Ok(()));
        assert_refused(
            edit(&project, path!("/root/outside/secret.txt"), cx).await,
            "outside the workspace",
        );
        assert_refused(edit(&project, "ws/.env", cx).await, "`private_files`");
        assert_refused(
            edit(&project, "ws/.git/config", cx).await,
            "`file_scan_exclusions`",
        );
        for named in [
            "ws/.zed/settings.json",
            "ws/link_zed/settings.json",
            "ws/src/../.zed/settings.json",
        ] {
            assert_refused(edit(&project, named, cx).await, "Zed's settings");
        }

        set_tool_rules(
            EDIT_TOOL,
            ToolRules {
                always_deny: patterns(&[r"(^|/)\.(husky|claude|vscode)(/|$)"], false),
                always_confirm: patterns(&[r"(^|/)Cargo\.toml$"], false),
                ..ToolRules::default()
            },
            cx,
        );
        for named in [
            "ws/.husky/pre-commit",
            ".husky/pre-commit",
            path!("/root/ws/.husky/pre-commit"),
            "ws/src/../.claude/settings.json",
        ] {
            assert_refused(edit(&project, named, cx).await, "`always_deny`");
        }
        assert_refused(
            edit(&project, "ws/Cargo.toml", cx).await,
            "can't ask for confirmation",
        );
        // `edit_file` rules don't govern reads.
        assert_eq!(read(&project, "ws/Cargo.toml", cx).await, Ok(()));
        assert_eq!(edit(&project, "ws/src/main.rs", cx).await, Ok(()));
    }

    #[gpui::test]
    async fn one_refused_file_refuses_the_whole_edit(cx: &mut TestAppContext) {
        init_test(cx);
        let project = workspace(true, cx).await;
        let mut async_cx = cx.to_async();
        let workspace = Workspace::new(&project, &mut async_cx).await;

        let allowed = [
            PathBuf::from(path!("/root/ws/src/main.rs")),
            PathBuf::from(path!("/root/ws/src/created.rs")),
            PathBuf::from(path!("/root/ws/Cargo.toml")),
        ];
        assert_eq!(
            workspace
                .check_edits(&project, &allowed, &mut async_cx)
                .await,
            Ok(())
        );

        let mut mixed = allowed.to_vec();
        mixed.push(PathBuf::from(path!("/root/ws/.env")));
        mixed.push(PathBuf::from(path!("/root/outside/secret.txt")));
        let refusal = workspace
            .check_edits(&project, &mixed, &mut async_cx)
            .await
            .expect_err("the edit should be refused");
        assert!(refusal.contains("`private_files`"), "{refusal}");
        assert!(refusal.contains("outside the workspace"), "{refusal}");
    }

    #[gpui::test]
    async fn the_code_at_references_outside_the_workspace_isnt_shown(cx: &mut TestAppContext) {
        init_test(cx);
        let project = workspace(true, cx).await;
        let fs = project.read_with(cx, |project, _| project.fs().clone());

        for (abs_path, expected) in [
            (path!("/root/ws/src/main.rs"), None),
            (
                path!("/root/ws/.env"),
                Some("the bridge doesn't read this file"),
            ),
            (path!("/root/other/file.txt"), Some("outside the workspace")),
        ] {
            let buffer = project
                .update(cx, |project, cx| project.open_local_buffer(abs_path, cx))
                .await
                .expect("open buffer");
            let location = Location {
                range: buffer.read_with(cx, |buffer, _| {
                    buffer.anchor_before(0)..buffer.anchor_before(0)
                }),
                buffer,
            };
            let withheld = cx.read(|cx| withhold_code(fs.as_ref(), &location, cx));
            assert_eq!(withheld, expected, "{abs_path}");
        }
    }

    #[test]
    fn tool_rules_mirror_zeds_agent_except_for_confirmations() {
        let spellings = ["src/main.rs".to_string(), "/ws/src/main.rs".to_string()];
        let permissions = |default, rules: Option<ToolRules>| ToolPermissions {
            default,
            tools: rules
                .map(|rules| (Arc::from(EDIT_TOOL), rules))
                .into_iter()
                .collect(),
        };

        // A `confirm` default lets Zed's agent edit project files without asking.
        let confirm_by_default = permissions(ToolPermissionMode::Confirm, None);
        assert_eq!(
            decide_tool_rules(EDIT_TOOL, &spellings, true, &confirm_by_default),
            Ok(())
        );

        let deny_by_default = permissions(ToolPermissionMode::Deny, None);
        assert!(decide_tool_rules(EDIT_TOOL, &spellings, true, &deny_by_default).is_err());
        assert_eq!(
            decide_tool_rules(EDIT_TOOL, &spellings, false, &deny_by_default),
            Ok(())
        );

        let denied_tool = permissions(
            ToolPermissionMode::Allow,
            Some(ToolRules {
                default: Some(ToolPermissionMode::Deny),
                always_allow: patterns(&["src/"], false),
                ..ToolRules::default()
            }),
        );
        assert_eq!(
            decide_tool_rules(EDIT_TOOL, &spellings, true, &denied_tool),
            Ok(())
        );
        assert!(
            decide_tool_rules(
                EDIT_TOOL,
                &["src/main.rs".to_string(), "/ws/lib.rs".to_string()],
                true,
                &denied_tool
            )
            .is_err()
        );

        let invalid = permissions(
            ToolPermissionMode::Allow,
            Some(ToolRules {
                invalid_patterns: vec![InvalidRegexPattern {
                    pattern: "(".to_string(),
                    rule_type: "always_deny".to_string(),
                    error: "unclosed group".to_string(),
                }],
                ..ToolRules::default()
            }),
        );
        assert!(decide_tool_rules(EDIT_TOOL, &spellings, false, &invalid).is_err());

        let confirm = permissions(
            ToolPermissionMode::Allow,
            Some(ToolRules {
                always_allow: patterns(&["main"], false),
                always_confirm: patterns(&["^/ws/"], false),
                ..ToolRules::default()
            }),
        );
        assert!(decide_tool_rules(EDIT_TOOL, &spellings, true, &confirm).is_err());
    }
}

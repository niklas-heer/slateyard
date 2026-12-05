//! Install the bundled agent skill into a repository or the user's home directory.

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use serde::Serialize;
use slateyard_model::ErrorCode;

use crate::error::CliError;

/// The agent skill compiled into this binary.
pub const SKILL_MD: &str = include_str!("../skill/SKILL.md");

/// Shared skill directory, below the repository or home directory.
const SKILLS_DIR: &str = ".agents/skills";
/// Where Claude Code looks for skills.
const CLAUDE_SKILLS_DIR: &str = ".claude/skills";
const SKILL_NAME: &str = "slateyard";
const SKILL_FILE: &str = "SKILL.md";
/// [`SKILLS_DIR`] as seen from `.claude`.
const RELATIVE_SKILLS_DIR: &str = "../.agents/skills";
/// Target of the Claude Code link, relative to [`CLAUDE_SKILLS_DIR`].
const RELATIVE_LINK: &str = "../../.agents/skills/slateyard";
const AGENTS_FILE: &str = "AGENTS.md";
const BEGIN: &str = "<!-- slateyard:begin -->";
const END: &str = "<!-- slateyard:end -->";
/// The managed `AGENTS.md` block, from marker to marker.
const AGENTS_BLOCK: &str = "<!-- slateyard:begin -->
## Slateyard

Agents and people coordinate work in this repository through the Slateyard task board. Before you
claim, report on, or finish a task, read `.agents/skills/slateyard/SKILL.md`. Name yourself with
`--agent <name>` or `SLATEYARD_AGENT` when you claim.
<!-- slateyard:end -->";

/// Where a skill is installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Inside one repository (or the current directory).
    Repo,
    /// In the user's home directory, for every repository.
    Global,
}

/// What an install did, or would do after a dry run.
#[derive(Debug, Serialize)]
pub struct Report {
    /// Repository-local or global.
    pub scope: Scope,
    /// Directory the paths were installed under.
    pub root: PathBuf,
    /// `true` when nothing was touched and `written` lists planned writes.
    pub dry_run: bool,
    /// Files and links created or updated.
    pub written: Vec<PathBuf>,
    /// Paths that were already current.
    pub unchanged: Vec<PathBuf>,
    /// Paths deliberately left alone.
    pub skipped: Vec<Skipped>,
}

/// A path the installer left alone.
#[derive(Debug, Serialize)]
pub struct Skipped {
    /// The path.
    pub path: PathBuf,
    /// Why it was left alone.
    pub reason: String,
}

impl Report {
    /// One line per path.
    pub fn text(&self) -> String {
        let verb = if self.dry_run { "would write" } else { "wrote" };
        let written = self
            .written
            .iter()
            .map(|path| format!("{verb} {}", path.display()));
        let unchanged = self
            .unchanged
            .iter()
            .map(|path| format!("unchanged {}", path.display()));
        written
            .chain(unchanged)
            .chain(self.skipped_lines())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Like [`Report::text`] without the paths that needed nothing.
    pub fn changes_text(&self) -> String {
        let mut text = String::new();
        for path in &self.written {
            // Writing into a `String` cannot fail.
            let _ = write!(text, "\nwrote {}", path.display());
        }
        for line in self.skipped_lines() {
            let _ = write!(text, "\n{line}");
        }
        text
    }

    fn skipped_lines(&self) -> impl Iterator<Item = String> {
        self.skipped
            .iter()
            .map(|skip| format!("skipped {}: {}", skip.path.display(), skip.reason))
    }
}

#[derive(Debug)]
enum Action {
    /// Replace the file at `destination`, which is the step's path with symlinks followed.
    Write {
        destination: PathBuf,
        content: String,
    },
    /// Create or repoint a symlink.
    Link {
        target: PathBuf,
    },
    Keep,
    Skip(&'static str),
}

#[derive(Debug)]
struct Step {
    path: PathBuf,
    action: Action,
}

/// Every change an install needs, worked out before anything is written.
#[derive(Debug)]
pub struct Plan {
    scope: Scope,
    root: PathBuf,
    steps: Vec<Step>,
}

/// The root of the working tree around `cwd`, or `cwd` itself outside Git. A linked worktree is
/// its own root, so an agent never writes into another checkout.
pub fn repo_root(cwd: &Path) -> PathBuf {
    cwd.ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(cwd)
        .to_path_buf()
}

/// The user's home directory.
pub fn home_dir() -> Result<PathBuf, CliError> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .ok_or_else(|| CliError::invalid("--global needs HOME to be an absolute path"))
}

/// Work out an install under `root`. `agents_md` applies to repository installs only.
pub fn plan(scope: Scope, root: &Path, agents_md: bool) -> Result<Plan, CliError> {
    let real_root = fs::canonicalize(root).map_err(|error| io_error("resolve", root, &error))?;
    let skill = root.join(SKILLS_DIR).join(SKILL_NAME).join(SKILL_FILE);
    let mut steps = vec![
        plan_file(scope, &real_root, skill, |_| Ok(SKILL_MD.to_owned()))?,
        plan_link(scope, root, &real_root)?,
    ];
    if scope == Scope::Repo && agents_md {
        let path = root.join(AGENTS_FILE);
        let shown = path.display().to_string();
        steps.push(plan_file(scope, &real_root, path, |current| {
            upsert_block(current.unwrap_or_default()).ok_or_else(|| {
                CliError::invalid(format!(
                    "{shown} needs exactly one `{BEGIN}` line followed by one `{END}` line: \
                     repair it, or pass --no-agents-md to `slateyard skill install`"
                ))
            })
        })?);
    }
    Ok(Plan {
        scope,
        root: root.to_path_buf(),
        steps,
    })
}

impl Plan {
    /// Carry the plan out, or only report it.
    pub fn apply(self, dry_run: bool) -> Result<Report, CliError> {
        let mut report = Report {
            scope: self.scope,
            root: self.root,
            dry_run,
            written: Vec::new(),
            unchanged: Vec::new(),
            skipped: Vec::new(),
        };
        for Step { path, action } in self.steps {
            match action {
                Action::Write {
                    destination,
                    content,
                } => {
                    if !dry_run {
                        replace_file(&destination, &content)
                            .map_err(|error| io_error("write", &path, &error))?;
                    }
                    report.written.push(path);
                }
                Action::Link { target } => {
                    if !dry_run {
                        replace_link(&path, &target)
                            .map_err(|error| io_error("link", &path, &error))?;
                    }
                    report.written.push(path);
                }
                Action::Keep => report.unchanged.push(path),
                Action::Skip(reason) => report.skipped.push(Skipped {
                    path,
                    reason: reason.to_owned(),
                }),
            }
        }
        Ok(report)
    }
}

fn plan_file(
    scope: Scope,
    real_root: &Path,
    path: PathBuf,
    wanted: impl FnOnce(Option<&str>) -> Result<String, CliError>,
) -> Result<Step, CliError> {
    let skip = |path, reason| {
        Ok(Step {
            path,
            action: Action::Skip(reason),
        })
    };
    let Some(destination) = resolve(&path)? else {
        return skip(path, "a broken symlink or a file is in the way");
    };
    // A cloned repository must not be able to redirect a write to the rest of the disk.
    if scope == Scope::Repo && !destination.starts_with(real_root) {
        return skip(path, "it resolves to a place outside the repository");
    }
    let current = match fs::read_to_string(&destination) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(io_error("read", &path, &error)),
    };
    let content = wanted(current.as_deref())?;
    let action = if current.as_deref() == Some(content.as_str()) {
        Action::Keep
    } else {
        Action::Write {
            destination,
            content,
        }
    };
    Ok(Step { path, action })
}

/// The `.claude/skills/slateyard` link to the shared skill directory.
fn plan_link(scope: Scope, root: &Path, real_root: &Path) -> Result<Step, CliError> {
    let path = root.join(CLAUDE_SKILLS_DIR).join(SKILL_NAME);
    let step = |action| {
        Ok(Step {
            path: path.clone(),
            action,
        })
    };
    let claude_skills = root.join(CLAUDE_SKILLS_DIR);
    // `.claude/skills` may itself link to `.agents/skills`: the skill is already visible there,
    // even while that directory does not exist yet.
    if fs::read_link(&claude_skills)
        .is_ok_and(|to| to == Path::new(RELATIVE_SKILLS_DIR) || to == root.join(SKILLS_DIR))
    {
        return step(Action::Keep);
    }
    let Some(parent) = resolve(&claude_skills)? else {
        return step(Action::Skip("a broken symlink or a file is in the way"));
    };
    if parent.exists() && !parent.is_dir() {
        return step(Action::Skip("a file is in the way"));
    }
    // The same directory reached some other way, for example `.claude` linked to `.agents`.
    if resolve(&root.join(SKILLS_DIR))?.as_ref() == Some(&parent) {
        return step(Action::Keep);
    }
    let redirected = parent != real_root.join(CLAUDE_SKILLS_DIR);
    let target = match (redirected, scope) {
        (false, _) => PathBuf::from(RELATIVE_LINK),
        (true, Scope::Global) => root.join(SKILLS_DIR).join(SKILL_NAME),
        (true, Scope::Repo) => {
            return step(Action::Skip(
                "`.claude` is a symlink to another place; link the skill there yourself",
            ));
        }
    };
    match fs::symlink_metadata(&path) {
        Ok(found) if found.file_type().is_symlink() => {
            let current = fs::read_link(&path).map_err(|error| io_error("read", &path, &error))?;
            if current == target {
                step(Action::Keep)
            } else {
                step(Action::Link { target })
            }
        }
        Ok(_) => step(Action::Skip(
            "a real file or directory is already there; remove it to link the installed skill",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => step(Action::Link { target }),
        Err(error) => Err(io_error("inspect", &path, &error)),
    }
}

/// `path` with every symlink in its existing part followed. `None` when a symlink is broken or a
/// file stands where a directory is needed.
fn resolve(path: &Path) -> Result<Option<PathBuf>, CliError> {
    for existing in path.ancestors() {
        match fs::symlink_metadata(existing) {
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                continue;
            }
            Err(error) => return Err(io_error("inspect", existing, &error)),
        }
        let (Ok(real), Ok(rest)) = (fs::canonicalize(existing), path.strip_prefix(existing)) else {
            return Ok(None);
        };
        if rest.as_os_str().is_empty() {
            return Ok(Some(real));
        }
        return Ok(real.is_dir().then(|| real.join(rest)));
    }
    Ok(None)
}

/// `current` with the managed block replaced in place, or appended when there is none. Text
/// outside the markers is kept byte for byte. `None` when the markers are unbalanced.
fn upsert_block(current: &str) -> Option<String> {
    let newline = if current.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let block = AGENTS_BLOCK.replace('\n', newline);
    let lines: Vec<&str> = current.split_inclusive('\n').collect();
    let positions = |marker: &str| -> Vec<usize> {
        lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.trim() == marker)
            .map(|(index, _)| index)
            .collect()
    };
    match (positions(BEGIN).as_slice(), positions(END).as_slice()) {
        ([], []) => {
            let mut next = current.to_owned();
            if !next.is_empty() {
                if !next.ends_with('\n') {
                    next.push_str(newline);
                }
                if !next.ends_with(&newline.repeat(2)) {
                    next.push_str(newline);
                }
            }
            next.push_str(&block);
            next.push_str(newline);
            Some(next)
        }
        (&[begin], &[end]) if begin < end => {
            let mut next: String = lines.iter().take(begin).copied().collect();
            next.push_str(&block);
            let end_line = lines.get(end)?;
            // Keep the end marker's own line ending, including none at the end of the file.
            next.push_str(end_line.strip_prefix(end_line.trim_end())?);
            next.extend(lines.iter().skip(end).skip(1).copied());
            Some(next)
        }
        _ => None,
    }
}

/// Write through a temporary sibling, so a failure never leaves a truncated file behind. An
/// existing file keeps its permissions.
fn replace_file(destination: &Path, content: &str) -> io::Result<()> {
    let (Some(parent), Some(name)) = (destination.parent(), destination.file_name()) else {
        return Err(io::Error::other("not a file path"));
    };
    fs::create_dir_all(parent)?;
    let draft = parent.join(format!(
        ".{}.slateyard-{}",
        name.to_string_lossy(),
        std::process::id()
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&draft)?;
    let result = file
        .write_all(content.as_bytes())
        .and_then(|()| match fs::metadata(destination) {
            Ok(found) => file.set_permissions(found.permissions()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        })
        .and_then(|()| fs::rename(&draft, destination));
    if result.is_err() {
        // The original error matters more than a failed cleanup.
        let _ = fs::remove_file(&draft);
    }
    result
}

/// Point `path` at `target`. Only ever removes an existing symlink.
fn replace_link(path: &Path, target: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::symlink_metadata(path).is_ok_and(|found| found.file_type().is_symlink()) {
        fs::remove_file(path)?;
    }
    symlink(target, path)
}

fn io_error(action: &str, path: &Path, error: &io::Error) -> CliError {
    CliError::new(
        ErrorCode::Io,
        format!("cannot {action} {}: {error}", path.display()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repository_copy_matches_the_bundled_skill() {
        assert_eq!(
            include_str!("../../../.agents/skills/slateyard/SKILL.md"),
            SKILL_MD,
            "copy crates/slateyard-cli/skill/SKILL.md to .agents/skills/slateyard/SKILL.md"
        );
    }

    #[test]
    fn bundled_skill_has_frontmatter_and_plain_prose() {
        let (frontmatter, body) = SKILL_MD
            .strip_prefix("---\n")
            .and_then(|rest| rest.split_once("\n---\n"))
            .expect("frontmatter");
        for line in [
            "name: slateyard",
            "license: MIT",
            "metadata:\n  slateyard-skill: \"1\"",
        ] {
            assert!(frontmatter.contains(line), "{line}");
        }
        let description = frontmatter
            .lines()
            .find_map(|line| line.strip_prefix("description: "))
            .expect("description");
        assert!(description.len() <= 1024, "{}", description.len());
        // Either would need quoting in a plain YAML scalar.
        assert!(!description.contains(": ") && !description.contains(" #"));
        assert!(body.contains("policy_denied"));
        assert!(!SKILL_MD.contains('\u{2014}'), "no em-dashes");
    }

    #[test]
    fn managed_block_is_appended_replaced_and_stable() {
        assert!(AGENTS_BLOCK.starts_with(BEGIN) && AGENTS_BLOCK.ends_with(END));
        let fresh = upsert_block("").expect("empty file");
        assert_eq!(fresh, format!("{AGENTS_BLOCK}\n"));
        assert_eq!(upsert_block(&fresh).as_ref(), Some(&fresh));

        for original in ["# Project", "# Project\n", "# Project\n\n"] {
            assert_eq!(
                upsert_block(original),
                Some(format!("# Project\n\n{AGENTS_BLOCK}\n")),
                "{original:?}"
            );
        }

        let stale = format!("before\n{BEGIN}\nold\n{END}\nafter, no newline");
        let updated = upsert_block(&stale).expect("replace");
        assert_eq!(
            updated,
            format!("before\n{AGENTS_BLOCK}\nafter, no newline")
        );
        assert_eq!(upsert_block(&updated).as_ref(), Some(&updated));

        let at_end = upsert_block(&format!("{BEGIN}\nold\n{END}")).expect("no final newline");
        assert_eq!(at_end, AGENTS_BLOCK);

        let windows = upsert_block("# Project\r\n").expect("crlf");
        assert!(!windows.replace("\r\n", "").contains('\n'), "{windows:?}");
        assert_eq!(upsert_block(&windows).as_ref(), Some(&windows));
    }

    #[test]
    fn markers_mentioned_in_prose_are_not_a_block() {
        let prose = format!("Slateyard writes between `{BEGIN}` and `{END}`.\n");
        let next = upsert_block(&prose).expect("append");
        assert!(next.starts_with(&prose));
        assert!(next.ends_with(&format!("{END}\n")));
    }

    #[test]
    fn unbalanced_markers_are_refused() {
        for broken in [
            format!("{BEGIN}\n"),
            format!("{END}\n"),
            format!("{END}\n{BEGIN}\n"),
            format!("{BEGIN}\n{END}\n{BEGIN}\n{END}\n"),
        ] {
            assert_eq!(upsert_block(&broken), None, "{broken:?}");
        }
    }
}

//! The `Branch` model: a `(repo_root, branch)` pair the agent is working on,
//! plus the helpers used to resolve "the current branch" from the environment.

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use std::path::{Path, PathBuf};

use crate::artifact::{self, NewRevision};
use crate::db::{now_iso, Db};

pub const MAX_TASK_TITLE_CHARS: usize = 72;
pub const MAX_GENERATED_TITLE_CHARS: usize = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "lowercase")]
#[sqlx(type_name = "TEXT", rename_all = "lowercase")]
pub enum TitleProvenance {
    Derived,
    Generated,
    User,
    Issue,
}

impl TitleProvenance {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Derived => "derived",
            Self::Generated => "generated",
            Self::User => "user",
            Self::Issue => "issue",
        }
    }

    pub const fn can_generate(self, explicit: bool) -> bool {
        matches!(self, Self::Derived) || (explicit && matches!(self, Self::Generated))
    }
}

impl std::str::FromStr for TitleProvenance {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "derived" => Ok(Self::Derived),
            "generated" => Ok(Self::Generated),
            "user" => Ok(Self::User),
            "issue" => Ok(Self::Issue),
            _ => Err(format!("unknown title provenance '{value}'")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Branch {
    pub id: String,
    pub repo_root: String,
    pub branch: String,
    pub base_branch: String,
    pub goal: String,
    pub title: String,
    pub title_provenance: TitleProvenance,
    /// The agent's current-state message, set via `loom status`. Free-form
    /// ("Wired up routes; tests pass"), shown even when the branch is calm. The
    /// attention *level* is a separate [`crate::tags`] tag.
    pub description: String,
    pub created_at: String,
    pub updated_at: String,
}

/// An 8-character lowercase-alphanumeric id (re-used for branches and sessions).
pub fn new_id() -> String {
    use rand::Rng;
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::rng();
    (0..8)
        .map(|_| CHARS[rng.random_range(0..CHARS.len())] as char)
        .collect()
}

/// Derive a human-readable title from goal text: its first non-empty line,
/// trimmed and length-capped.
pub fn derive_title(goal: &str) -> String {
    let first = goal
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if first.is_empty() {
        return "Untitled".to_string();
    }
    if first.chars().count() > MAX_TASK_TITLE_CHARS {
        let t: String = first.chars().take(MAX_TASK_TITLE_CHARS - 1).collect();
        format!("{t}…")
    } else {
        first.to_string()
    }
}

/// Sanitize untrusted generated output into a single plain-text task label.
/// Manual titles keep their punctuation; model-authored labels additionally
/// lose common Markdown wrappers so no client has to interpret markup.
pub fn sanitize_generated_title(input: &str) -> Option<String> {
    let first = input.lines().map(str::trim).find(|line| !line.is_empty())?;
    let first = first
        .strip_prefix("Title:")
        .or_else(|| first.strip_prefix("Task:"))
        .unwrap_or(first)
        .trim()
        .trim_matches(['`', '"', '\'', '*', '_', '#']);
    let plain: String = first
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | '`') {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let collapsed = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    if collapsed.chars().count() <= MAX_GENERATED_TITLE_CHARS {
        return Some(collapsed);
    }
    let prefix: String = collapsed
        .chars()
        .take(MAX_GENERATED_TITLE_CHARS - 1)
        .collect();
    Some(format!("{prefix}…"))
}

/// Normalize a human-authored task label without interpreting its punctuation.
pub fn sanitize_user_title(input: &str) -> Option<String> {
    let collapsed = input
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        return None;
    }
    if collapsed.chars().count() <= MAX_TASK_TITLE_CHARS {
        return Some(collapsed);
    }
    let prefix: String = collapsed.chars().take(MAX_TASK_TITLE_CHARS - 1).collect();
    Some(format!("{prefix}…"))
}

#[derive(Debug, Clone)]
pub enum TitleUpdate {
    Applied(Branch),
    Stale(Branch),
    Missing,
}

/// Turn free text into a short kebab-case slug suitable for a branch name.
pub fn slugify(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= 32 {
            break;
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        "branch".to_string()
    } else {
        out
    }
}

// ---------------------------------------------------------------------------
// CRUD
// ---------------------------------------------------------------------------

const BRANCH_COLUMNS: &str =
    "id, repo_root, branch, base_branch, goal, title, title_provenance, description, \
     created_at, updated_at";

fn select_branches(suffix: &str) -> String {
    // Keep the column list stable across rolling upgrades. An older process can
    // still be draining while a replacement adds a column; SQLite may recompile
    // `SELECT *` after sqlx captured the old row metadata and panic while
    // materializing the wider row.
    format!("SELECT {BRANCH_COLUMNS} FROM branches {suffix}")
}

pub async fn get(db: &Db, id: &str) -> Result<Option<Branch>> {
    let query = select_branches("WHERE id = ?");
    let row = sqlx::query_as::<_, Branch>(&query)
        .bind(id)
        .fetch_optional(db)
        .await?;
    Ok(row)
}

pub async fn find_by_repo_branch(db: &Db, repo_root: &str, branch: &str) -> Result<Option<Branch>> {
    let query = select_branches("WHERE repo_root = ? AND branch = ?");
    let row = sqlx::query_as::<_, Branch>(&query)
        .bind(repo_root)
        .bind(branch)
        .fetch_optional(db)
        .await?;
    Ok(row)
}

pub async fn list(db: &Db) -> Result<Vec<Branch>> {
    let query = select_branches("ORDER BY created_at DESC");
    let rows = sqlx::query_as::<_, Branch>(&query).fetch_all(db).await?;
    Ok(rows)
}

/// Look up a branch by id, exact `repo:branch` spec, exact name, or id prefix.
///
/// A name or prefix can match several branches — branch names are unique per
/// repository, not globally — and the newest wins. Authorization compares the
/// resolved row rather than the key, so a key that resolves widely still only
/// reaches what the caller may reach.
pub async fn resolve_key(db: &Db, key: &str) -> Result<Option<Branch>> {
    // An empty key names nothing. Left to the prefix arm below it would become
    // `id LIKE '%'` and resolve to the newest branch in the database.
    if key.is_empty() {
        return Ok(None);
    }
    if let Some(b) = get(db, key).await? {
        return Ok(Some(b));
    }
    if let Some((repo, branch)) = key.split_once(':') {
        if let Some(b) = find_by_repo_branch(db, repo, branch).await? {
            return Ok(Some(b));
        }
    }
    let query =
        select_branches(r"WHERE branch = ? OR id LIKE ? ESCAPE '\' ORDER BY created_at DESC");
    let matches = sqlx::query_as::<_, Branch>(&query)
        .bind(key)
        .bind(format!("{}%", like_prefix(key)))
        .fetch_all(db)
        .await?;
    Ok(matches.into_iter().next())
}

/// Quote a caller's string so `LIKE` reads it literally.
///
/// `_` matches any one character and `%` any run of them, so an unquoted key
/// matched by wildcard as well as by prefix: `a_c` matched the id `abc`.
fn like_prefix(key: &str) -> String {
    let mut quoted = String::with_capacity(key.len());
    for ch in key.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    quoted
}

/// Create a new branch row.
pub async fn insert(
    db: &Db,
    id: &str,
    repo_root: &str,
    branch: &str,
    base_branch: &str,
) -> Result<Branch> {
    let now = now_iso();
    sqlx::query(
        "INSERT INTO branches (id, repo_root, branch, base_branch, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(repo_root)
    .bind(branch)
    .bind(base_branch)
    .bind(&now)
    .bind(&now)
    .execute(db)
    .await?;
    tracing::info!(id = %id, repo_root = %repo_root, branch = %branch, base_branch = %base_branch, "branch created");
    get(db, id)
        .await?
        .ok_or_else(|| anyhow!("branch vanished after insert"))
}

/// Get or create a branch by `(repo_root, branch)`.
pub async fn upsert(db: &Db, repo_root: &str, branch: &str, base_branch: &str) -> Result<Branch> {
    if let Some(b) = find_by_repo_branch(db, repo_root, branch).await? {
        return Ok(b);
    }
    let id = new_id();
    insert(db, &id, repo_root, branch, base_branch).await
}

/// Record the ref a branch was actually forked from. A deferred launch stamps
/// the branch row with a provisional base before resolving the fork point, so
/// the provisioning task corrects it once the worktree exists.
pub async fn set_base_branch(db: &Db, id: &str, base_branch: &str) -> Result<()> {
    sqlx::query("UPDATE branches SET base_branch = ?, updated_at = ? WHERE id = ?")
        .bind(base_branch)
        .bind(now_iso())
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Write the branch's goal: append a `goal` artifact revision (the source of
/// truth) authored by `author` (`"user"` | `"agent"`), then refresh the
/// denormalized `branches.goal` cache. Every goal setter should go through
/// this function; code that writes the goal artifact directly instead
/// refreshes the cache via [`sync_goal_cache`].
pub async fn set_goal(db: &Db, id: &str, goal: &str, author: &str) -> Result<()> {
    let Some(branch) = get(db, id).await? else {
        return Ok(());
    };
    artifact::write(
        db,
        &NewRevision {
            repo_root: &branch.repo_root,
            branch_id: Some(id),
            name: "goal",
            kind: "markdown",
            title: "Goal",
            content: goal,
            author,
        },
    )
    .await?;
    sync_goal_cache(db, id).await
}

/// Refresh the `branches.goal` cache column from the live `goal` artifact's
/// latest revision — the artifact is the source of truth, so this keeps the
/// denormalized column in step. Call after any write to the goal artifact that
/// does not go through [`set_goal`]. No-op when no goal artifact exists yet.
pub async fn sync_goal_cache(db: &Db, id: &str) -> Result<()> {
    let Some(branch) = get(db, id).await? else {
        return Ok(());
    };
    let Some(a) = artifact::get(db, &branch.repo_root, id, "goal").await? else {
        return Ok(());
    };
    let Some(version) = artifact::latest_version(db, a.id).await? else {
        return Ok(());
    };
    sqlx::query("UPDATE branches SET goal = ?, updated_at = ? WHERE id = ?")
        .bind(&version.content)
        .bind(now_iso())
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// The branch's authoritative goal: the latest `goal` artifact revision's
/// content, or the cached column when no goal artifact exists yet. Reads the
/// source of truth, so an in-session edit through the artifact store shows up
/// immediately in the summary/orientation.
pub async fn current_goal(db: &Db, branch: &Branch) -> Result<String> {
    if let Some(a) = artifact::get(db, &branch.repo_root, &branch.id, "goal").await? {
        if let Some(version) = artifact::latest_version(db, a.id).await? {
            return Ok(version.content);
        }
    }
    Ok(branch.goal.clone())
}

pub async fn set_title(db: &Db, id: &str, title: &str, provenance: TitleProvenance) -> Result<()> {
    sqlx::query(
        "UPDATE branches
         SET title = ?, title_provenance = ?, updated_at = ?
         WHERE id = ?",
    )
    .bind(title)
    .bind(provenance)
    .bind(now_iso())
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// Replace a title only while both the observed label and its ownership still
/// match. Human rename and generated refresh use this same domain operation.
pub async fn replace_title(
    db: &Db,
    id: &str,
    expected_title: &str,
    expected_provenance: TitleProvenance,
    title: &str,
    provenance: TitleProvenance,
) -> Result<TitleUpdate> {
    let result = sqlx::query(
        "UPDATE branches
         SET title = ?, title_provenance = ?, updated_at = ?
         WHERE id = ? AND title = ? AND title_provenance = ?",
    )
    .bind(title)
    .bind(provenance)
    .bind(now_iso())
    .bind(id)
    .bind(expected_title)
    .bind(expected_provenance)
    .execute(db)
    .await?;
    let current = get(db, id).await?;
    Ok(match (result.rows_affected(), current) {
        (1, Some(branch)) => TitleUpdate::Applied(branch),
        (_, Some(branch)) => TitleUpdate::Stale(branch),
        (_, None) => TitleUpdate::Missing,
    })
}

/// Replace a generated title only while its goal and observed label ownership
/// still match the prompt source. Goal edits invalidate model output even when
/// the deterministic fallback title itself has not changed.
pub async fn replace_title_from_goal(
    db: &Db,
    id: &str,
    expected_goal: &str,
    expected_title: &str,
    expected_provenance: TitleProvenance,
    title: &str,
) -> Result<TitleUpdate> {
    let result = sqlx::query(
        "UPDATE branches
         SET title = ?, title_provenance = ?, updated_at = ?
         WHERE id = ? AND goal = ? AND title = ? AND title_provenance = ?",
    )
    .bind(title)
    .bind(TitleProvenance::Generated)
    .bind(now_iso())
    .bind(id)
    .bind(expected_goal)
    .bind(expected_title)
    .bind(expected_provenance)
    .execute(db)
    .await?;
    let current = get(db, id).await?;
    Ok(match (result.rows_affected(), current) {
        (1, Some(branch)) => TitleUpdate::Applied(branch),
        (_, Some(branch)) => TitleUpdate::Stale(branch),
        (_, None) => TitleUpdate::Missing,
    })
}

pub async fn set_description(db: &Db, id: &str, description: &str) -> Result<()> {
    sqlx::query("UPDATE branches SET description = ?, updated_at = ? WHERE id = ?")
        .bind(description)
        .bind(now_iso())
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn delete(db: &Db, id: &str) -> Result<()> {
    // Looked up first (best-effort) so the deletion is logged with the branch
    // name and repo, not just the opaque id.
    let existing = get(db, id).await.ok().flatten();
    sqlx::query("DELETE FROM branches WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    match existing {
        Some(b) => {
            tracing::info!(id = %id, repo_root = %b.repo_root, branch = %b.branch, "branch deleted")
        }
        None => tracing::info!(id = %id, "branch deleted"),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Branch resolution from environment + cwd
// ---------------------------------------------------------------------------

/// Walk up from `dir` looking for a `.git` entry (either a directory or a file
/// that points at a worktree's git dir). Returns the directory containing it.
fn find_git_dir(dir: &Path) -> Option<PathBuf> {
    let mut cur = dir.to_path_buf();
    loop {
        let candidate = cur.join(".git");
        if candidate.exists() {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
}

/// Read the current branch by parsing `<git_dir>/HEAD`.
///
/// HEAD is the simplest thing that works without spawning git, which keeps cold
/// start fast. A detached HEAD yields `None` (the agent should run inside an
/// attached branch).
fn read_head_branch(repo_root: &Path) -> Option<String> {
    // For a primary worktree, HEAD lives at .git/HEAD. For a linked worktree,
    // .git is a file pointing at `gitdir: <path>` and HEAD is at <path>/HEAD.
    let dot_git = repo_root.join(".git");
    let head_path = if dot_git.is_dir() {
        dot_git.join("HEAD")
    } else if let Ok(contents) = std::fs::read_to_string(&dot_git) {
        let trimmed = contents.trim();
        let gitdir = trimmed.strip_prefix("gitdir:")?.trim();
        PathBuf::from(gitdir).join("HEAD")
    } else {
        return None;
    };
    let head = std::fs::read_to_string(head_path).ok()?;
    let line = head.trim();
    line.strip_prefix("ref: refs/heads/").map(str::to_string)
}

/// Find the **primary** worktree (the repo's main checkout) from a worktree's
/// `.git` file. Returns `repo_root` itself when called on the primary tree.
fn primary_worktree(dir: &Path) -> PathBuf {
    let dot_git = dir.join(".git");
    if dot_git.is_dir() {
        return dir.to_path_buf();
    }
    // Linked worktree: parse `gitdir: <abs path to .git/worktrees/<name>>`.
    if let Ok(contents) = std::fs::read_to_string(&dot_git) {
        if let Some(gitdir) = contents
            .trim()
            .strip_prefix("gitdir:")
            .map(str::trim)
            .map(PathBuf::from)
        {
            // The primary repo's `.git` dir is the parent of `worktrees/<name>`.
            // e.g. /repo/.git/worktrees/foo  → /repo/.git → /repo
            let primary_git = gitdir.parent().and_then(Path::parent);
            if let Some(g) = primary_git {
                if let Some(p) = g.parent() {
                    return p.to_path_buf();
                }
            }
        }
    }
    dir.to_path_buf()
}

/// Resolve the branch the current process is operating on. Order:
///   1. `$WEAVER_BRANCH` (an internal branch id, set by `loom session launch`)
///   2. Walk up from `cwd` to find a git checkout, read `HEAD`, and look up
///      `(repo_root, branch)` in the `branches` table. Auto-creates the row
///      on first call.
pub async fn resolve(db: &Db) -> Result<Branch> {
    if let Ok(id) = std::env::var("WEAVER_BRANCH") {
        if !id.is_empty() {
            if let Some(b) = get(db, &id).await? {
                return Ok(b);
            }
        }
    }
    let cwd = std::env::current_dir().context("getting cwd")?;
    resolve_from_path(db, &cwd).await
}

/// Resolve (and, on first write, create) the branch row for the git checkout
/// containing `dir`. Errors when `dir` is not inside a git repo or when HEAD is
/// detached.
pub async fn resolve_from_path(db: &Db, dir: &Path) -> Result<Branch> {
    let canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let worktree = find_git_dir(&canonical).ok_or_else(|| {
        anyhow!(
            "not inside a git repository (and $WEAVER_BRANCH is not set): {}",
            canonical.display()
        )
    })?;
    let branch = read_head_branch(&worktree).ok_or_else(|| {
        anyhow!(
            "could not determine branch from HEAD (detached?): {}",
            worktree.display()
        )
    })?;
    let repo_root = primary_worktree(&worktree);
    let repo_root_str = repo_root.canonicalize().unwrap_or(repo_root.clone());
    upsert(db, &repo_root_str.display().to_string(), &branch, "main").await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_basics() {
        assert_eq!(slugify("Add a /health endpoint!"), "add-a-health-endpoint");
        assert_eq!(slugify("   "), "branch");
        assert!(slugify(&"x".repeat(100)).len() <= 32);
    }

    #[test]
    fn derive_title_uses_first_line() {
        assert_eq!(
            derive_title("Add a /health endpoint"),
            "Add a /health endpoint"
        );
        assert_eq!(derive_title("\n\nFix the bug\nmore detail"), "Fix the bug");
        assert_eq!(derive_title("   "), "Untitled");
        assert!(derive_title(&"x".repeat(200)).chars().count() <= 72);
    }

    #[test]
    fn generated_titles_are_plain_single_line_and_bounded() {
        assert_eq!(
            sanitize_generated_title("  **Title: `Fix <auth>\\nflow`**\nextra"),
            Some("Title: Fix auth \\nflow".to_string())
        );
        let title = sanitize_generated_title(&"x".repeat(100)).unwrap();
        assert_eq!(title.chars().count(), MAX_GENERATED_TITLE_CHARS);
        assert!(title.ends_with('…'));
        assert_eq!(sanitize_generated_title("\n\t"), None);
        assert_eq!(
            sanitize_user_title("  Fix <auth>\n flow  "),
            Some("Fix <auth> flow".to_string())
        );
    }

    #[tokio::test]
    async fn title_replace_is_provenance_aware_compare_and_swap() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let branch = insert(&db, "b1", "/repo", "weaver/task", "main")
            .await
            .unwrap();
        set_title(&db, &branch.id, "Initial", TitleProvenance::Derived)
            .await
            .unwrap();
        let TitleUpdate::Applied(updated) = replace_title(
            &db,
            &branch.id,
            "Initial",
            TitleProvenance::Derived,
            "Generated",
            TitleProvenance::Generated,
        )
        .await
        .unwrap() else {
            panic!("expected applied title");
        };
        assert_eq!(updated.title_provenance, TitleProvenance::Generated);

        let TitleUpdate::Stale(current) = replace_title(
            &db,
            &branch.id,
            "Initial",
            TitleProvenance::Derived,
            "Late",
            TitleProvenance::Generated,
        )
        .await
        .unwrap() else {
            panic!("expected stale title");
        };
        assert_eq!(current.title, "Generated");

        set_title(&db, &branch.id, "Fallback", TitleProvenance::Derived)
            .await
            .unwrap();
        set_goal(&db, &branch.id, "new goal", "user").await.unwrap();
        let TitleUpdate::Stale(current) = replace_title_from_goal(
            &db,
            &branch.id,
            "old goal",
            "Fallback",
            TitleProvenance::Derived,
            "Stale generation",
        )
        .await
        .unwrap() else {
            panic!("expected goal fence to reject stale output");
        };
        assert_eq!(current.title, "Fallback");
    }

    #[test]
    fn new_id_shape() {
        let id = new_id();
        assert_eq!(id.len(), 8);
        assert!(id.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[tokio::test]
    async fn upsert_is_idempotent() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let b1 = upsert(&db, "/r", "main", "main").await.unwrap();
        let b2 = upsert(&db, "/r", "main", "main").await.unwrap();
        assert_eq!(b1.id, b2.id);
    }

    #[tokio::test]
    async fn resolve_uses_env_branch_id() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let b = upsert(&db, "/r", "main", "main").await.unwrap();
        std::env::set_var("WEAVER_BRANCH", &b.id);
        let resolved = resolve(&db).await.unwrap();
        std::env::remove_var("WEAVER_BRANCH");
        assert_eq!(resolved.id, b.id);
    }

    #[tokio::test]
    async fn resolve_from_a_real_git_checkout() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let repo = tempfile::tempdir().unwrap();
        std::process::Command::new("git")
            .args(["init", "-b", "feature-x"])
            .current_dir(repo.path())
            .status()
            .unwrap();
        let b = resolve_from_path(&db, repo.path()).await.unwrap();
        assert_eq!(b.branch, "feature-x");
        // Idempotent — second call returns the same row.
        let b2 = resolve_from_path(&db, repo.path()).await.unwrap();
        assert_eq!(b.id, b2.id);
    }

    #[tokio::test]
    async fn set_goal_creates_artifact_and_syncs_cache() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let b = upsert(&db, "/r", "main", "main").await.unwrap();
        assert_eq!(b.goal, "");

        set_goal(&db, &b.id, "Ship the thing", "user")
            .await
            .unwrap();

        let a = crate::artifact::get(&db, "/r", &b.id, "goal")
            .await
            .unwrap()
            .expect("goal artifact created");
        assert_eq!(a.rev, 1);
        assert_eq!(a.title, "Goal");
        let v = crate::artifact::latest_version(&db, a.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(v.content, "Ship the thing");
        assert_eq!(v.author, "user");

        let refreshed = get(&db, &b.id).await.unwrap().unwrap();
        assert_eq!(refreshed.goal, "Ship the thing");
    }

    #[tokio::test]
    async fn set_goal_twice_appends_rev_and_cache_follows() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let b = upsert(&db, "/r", "main", "main").await.unwrap();

        set_goal(&db, &b.id, "First goal", "user").await.unwrap();
        set_goal(&db, &b.id, "Second goal", "agent").await.unwrap();

        let a = crate::artifact::get(&db, "/r", &b.id, "goal")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(a.rev, 2);
        let v = crate::artifact::latest_version(&db, a.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(v.content, "Second goal");
        assert_eq!(v.author, "agent");

        let refreshed = get(&db, &b.id).await.unwrap().unwrap();
        assert_eq!(refreshed.goal, "Second goal");
    }

    #[tokio::test]
    async fn current_goal_reads_artifact_even_when_cache_is_stale() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let b = upsert(&db, "/r", "main", "main").await.unwrap();
        set_goal(&db, &b.id, "Original goal", "user").await.unwrap();

        // Write a new artifact revision directly (bypassing set_goal), so the
        // cached `branches.goal` column goes stale.
        crate::artifact::write(
            &db,
            &crate::artifact::NewRevision {
                repo_root: "/r",
                branch_id: Some(&b.id),
                name: "goal",
                kind: "markdown",
                title: "Goal",
                content: "Edited in place",
                author: "user",
            },
        )
        .await
        .unwrap();

        let stale = get(&db, &b.id).await.unwrap().unwrap();
        assert_eq!(stale.goal, "Original goal", "cache not yet refreshed");

        // current_goal reads the artifact's latest revision, not the stale cache.
        assert_eq!(current_goal(&db, &stale).await.unwrap(), "Edited in place");

        // sync_goal_cache catches the cache column up.
        sync_goal_cache(&db, &b.id).await.unwrap();
        let synced = get(&db, &b.id).await.unwrap().unwrap();
        assert_eq!(synced.goal, "Edited in place");
    }

    #[tokio::test]
    async fn current_goal_falls_back_to_cache_when_no_artifact() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let mut b = upsert(&db, "/r", "main", "main").await.unwrap();
        b.goal = "Column-only goal".to_string();
        assert_eq!(current_goal(&db, &b).await.unwrap(), "Column-only goal");
    }
}

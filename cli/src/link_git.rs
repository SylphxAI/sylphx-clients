//! Keep workstation defaults local even in a linked worktree (.git is a file).
use super::Link;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

fn exclude(dir: &Path) -> Result<(), String> {
    if !dir.ancestors().any(|d| d.join(".git").exists()) {
        return Ok(());
    }
    let git = |args: &[&str]| {
        Command::new("git")
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args(args)
            .output()
            .map_err(|e| format!("git: {e}"))
    };
    let ignored = || match git(&["check-ignore", "-q", "--", ".sylphx/project.json"])?
        .status
        .code()
    {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err("cannot check project link exclusion".to_string()),
    };
    if ignored()? {
        return Ok(());
    }
    if git(&["ls-files", "--error-unmatch", "--", ".sylphx/project.json"])?
        .status
        .success()
    {
        return Err("refusing to overwrite tracked .sylphx/project.json".into());
    }
    let out = git(&["rev-parse", "--git-path", "info/exclude"])?;
    if !out.status.success() {
        return Err("cannot locate Git exclusions".into());
    }
    let name = std::str::from_utf8(&out.stdout).map_err(|e| e.to_string())?;
    let path = dir.join(name.trim_end());
    if std::fs::read_to_string(&path)
        .is_ok_and(|s| s.lines().any(|line| line == "**/.sylphx/project.json"))
    {
        return Err("repository rules override the project link exclusion".into());
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(b"\n**/.sylphx/project.json\n")
        .map_err(|e| e.to_string())?;
    if !ignored()? {
        return Err("Git does not ignore .sylphx/project.json; check repository rules".into());
    }
    Ok(())
}

/// The nearest `.sylphx/project.json` at or above `start` that names an org,
/// project or env, stopping at the first Git worktree root.
///
/// A file in another shape (the older `{orgId, projectId}` link) parses as an
/// empty link; it is not a link, so the walk goes on upward and, with none
/// found, the key's own scope (`whoami`) applies. One warning names the file.
pub fn find_link(start: &Path) -> Option<(PathBuf, Link)> {
    let mut dir = Some(start);
    while let Some(d) = dir {
        let p = d.join(".sylphx").join("project.json");
        if let Ok(text) = std::fs::read_to_string(&p) {
            match serde_json::from_str::<Link>(&text) {
                Ok(link) if link != Link::default() => return Some((p, link)),
                _ => eprintln!(
                    "warning: ignoring {}: not a link (expected org, project or env)",
                    p.display()
                ),
            }
        }
        if d.join(".git").exists() {
            break;
        }
        dir = d.parent();
    }
    None
}

pub fn write_link(dir: &Path, link: &Link) -> Result<PathBuf, String> {
    link.validate()?;
    exclude(dir)?;
    let d = dir.join(".sylphx");
    std::fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
    let p = d.join("project.json");
    let text = serde_json::to_string_pretty(link).map_err(|e| e.to_string())? + "\n";
    std::fs::write(&p, text).map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn linked_publication_preserves_requested_tip_and_local_defaults_after_repack_failure() {
        let tmp = std::env::temp_dir().join(format!("sylphx-link-{}", std::process::id()));
        let root = tmp.as_path();
        std::fs::create_dir(root).unwrap();
        let link = |id: &str| Link {
            org: "orgs/example".into(),
            project: format!("orgs/example/projects/{id}"),
            env: String::new(),
        };
        let repo = root.join("repo");
        let wt = root.join("review");
        git(root, &["init", "-b", "main", "repo"]);
        git(root, &["init", "--bare", "remote"]);
        git(&repo, &["commit", "--allow-empty", "-m", "base"]);
        git(&repo, &["switch", "-c", "feature"]);
        git(&repo, &["commit", "--allow-empty", "-m", "feature"]);
        let tip = git(&repo, &["rev-parse", "HEAD"]);
        git(&repo, &["switch", "main"]);
        let lock = repo.join(".git/objects/pack/multi-pack-index.lock");
        std::fs::write(&lock, "busy").unwrap();
        let failure = Command::new("git")
            .current_dir(&repo)
            .args(["repack", "-ad", "--write-midx"])
            .output()
            .unwrap();
        assert!(!failure.status.success());
        assert!(String::from_utf8_lossy(&failure.stderr).contains("multi-pack-index.lock"));
        std::fs::remove_file(lock).unwrap();
        git(&repo, &["repack", "-ad", "--write-midx"]);
        git(
            &repo,
            &["worktree", "add", "-b", "review", "../review", &tip],
        );
        assert_eq!(git(&wt, &["rev-parse", "HEAD"]), tip);
        write_link(root, &link("outer")).unwrap();
        assert!(find_link(&wt).is_none());
        write_link(&wt, &link("review")).unwrap();
        write_link(&repo, &link("main")).unwrap();
        let exclusions = repo.join(".git/info/exclude");
        let before = std::fs::read(&exclusions).unwrap();
        write_link(&wt, &link("review")).unwrap();
        assert_eq!(std::fs::read(exclusions).unwrap(), before);
        assert_eq!(find_link(&wt.join(".sylphx")).unwrap().1, link("review"));
        assert_eq!(find_link(&repo).unwrap().1, link("main"));
        std::fs::write(wt.join(".sylphx/keep"), "ship").unwrap();
        git(&wt, &["add", "-A"]);
        git(&wt, &["commit", "-m", "publish"]);
        git(&wt, &["push", "../remote", "HEAD:refs/heads/review"]);
        let remote = root.join("remote");
        assert_eq!(git(&remote, &["rev-parse", "review^"]), tip);
        assert_eq!(
            git(&remote, &["ls-tree", "-r", "--name-only", "review"]),
            ".sylphx/keep"
        );
        git(&wt, &["add", "-f", ".sylphx/project.json"]);
        assert!(write_link(&wt, &link("other")).is_err());
        assert_eq!(find_link(&wt).unwrap().1, link("review"));
        std::fs::remove_dir_all(root).unwrap();
    }
}

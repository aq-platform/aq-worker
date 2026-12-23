//! Offline filters and verified hydration helpers. End-to-end support is not advertised.
use super::*;

mod candidate;
mod hydration;
mod preparation;
pub use candidate::LfsRangeInventory;
pub use preparation::LfsPreparation;
pub mod objects;
pub(crate) use hydration::verify_hydrated_entry;
pub use hydration::{HydratedLfsSources, LfsUsage};

/// Existing checkpoint identity plus its original repository binding generation.
#[derive(Clone, Copy)]
pub struct LfsCheckpoint {
    pub operation: Uuid,
    pub binding_generation: u64,
}

pub const MISSING_CLIENT: &str = "offline LFS clean unavailable: install the pinned Git LFS alongside the trusted Git executable and restart the worker";

impl NodeGit {
    // Resolve only against the explicitly configured, trusted Git installation.
    // Never consult the caller's PATH, current directory or worktree.
    pub(crate) fn trusted_path(&self) -> String {
        let mut paths = Vec::new();
        for git in [
            Some(self.git.clone()),
            std::fs::canonicalize(&self.git).ok(),
        ]
        .into_iter()
        .flatten()
        {
            if git.is_absolute()
                && let Some(parent) = git.parent().and_then(Path::to_str)
                && !paths.contains(&parent.to_owned())
            {
                paths.push(parent.to_owned());
            }
        }
        for fallback in ["/usr/bin", "/bin"] {
            if !paths.iter().any(|p| p == fallback) {
                paths.push(fallback.into());
            }
        }
        paths.join(":")
    }

    /// Local capability for future routing; callers must not infer full LFS support.
    /// Missing LFS does not prevent ordinary repository operations.
    pub fn offline_lfs_version(&self) -> Result<String> {
        self.ok(Path::new("/"), &["lfs", "version"], None)
            .context(MISSING_CLIENT)
    }

    /// Caller holds the existing shared repository lock. Install once per repository,
    /// including older caches after a restart. No hooks, global config or credentials.
    pub(crate) fn prepare_offline_lfs(&self, repo: &Path) -> Result<()> {
        if self
            .run(repo, &["config", "--local", "--get", "aq.offlineLfs"], None)?
            .stdout
            .trim()
            == "1"
        {
            return Ok(());
        }
        // Do not execute any other configured filter. Preserve unrelated trusted config.
        let filters = self.run(
            repo,
            &[
                "config",
                "--local",
                "--name-only",
                "--get-regexp",
                "^filter\\.",
            ],
            None,
        )?;
        for key in filters.stdout.lines() {
            if let Some(driver) = key
                .strip_prefix("filter.")
                .and_then(|k| k.rsplit_once('.').map(|v| v.0))
                && driver != "lfs"
            {
                for (suffix, value) in [
                    ("clean", ""),
                    ("smudge", ""),
                    ("process", ""),
                    ("required", "false"),
                ] {
                    self.ok(
                        repo,
                        &[
                            "config",
                            "--local",
                            &format!("filter.{driver}.{suffix}"),
                            value,
                        ],
                        None,
                    )?;
                }
            }
        }
        if self.offline_lfs_version().is_err() {
            return Ok(());
        }
        self.ok(
            repo,
            &["lfs", "install", "--local", "--skip-repo", "--skip-smudge"],
            None,
        )
        .context(MISSING_CLIENT)?;
        self.ok(repo, &["config", "--local", "aq.offlineLfs", "1"], None)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{git_executable, node};

    #[test]
    fn a_tree_listing_over_a_mebibyte_is_inspected_whole() {
        // aq-server's `ls-tree -r -l -z` passed 1 MiB; a stdout cut to its tail failed
        // every candidate with "invalid candidate Git tree".
        let temp = tempfile::tempdir().unwrap();
        let node = node(temp.path());
        node.ok(temp.path(), &["init", "--bare", "--quiet"], None)
            .unwrap();
        let blob = node
            .run_with_stdin(temp.path(), &["hash-object", "-w", "--stdin"], b"x\n")
            .unwrap();
        let blob = blob.stdout.trim();
        let mut entries = Vec::new();
        for i in 0..12_000 {
            entries.extend_from_slice(
                format!("100644 blob {blob}\ta-long-file-name-that-widens-each-listing-record-{i:08}.txt\0")
                    .as_bytes(),
            );
        }
        let tree = node
            .run_with_stdin(temp.path(), &["mktree", "-z"], &entries)
            .unwrap();
        assert!(tree.ok, "{}", tree.stderr);
        let commit = node
            .ok(
                temp.path(),
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "commit-tree",
                    tree.stdout.trim(),
                    "-m",
                    "wide",
                ],
                None,
            )
            .unwrap();
        let listing = node
            .ok(temp.path(), &["ls-tree", "-r", "-l", "-z", &commit], None)
            .unwrap();
        assert!(listing.len() > 1 << 20, "{} bytes", listing.len());
        let manifest = node.inspect_commit_lfs(temp.path(), &commit).unwrap();
        assert!(manifest.entries.is_empty());
    }

    #[test]
    fn stripped_environment_ignores_checkout_binaries_and_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let node = node(temp.path());
        let command = node.command(temp.path(), &["--version"], None, None);
        let env: std::collections::BTreeMap<_, _> = command
            .get_envs()
            .map(|(k, v)| (k.to_str().unwrap(), v.unwrap().to_str().unwrap()))
            .collect();
        assert_eq!(env["HOME"], "/dev/null");
        assert_eq!(env["NETRC"], "/dev/null");
        assert_eq!(env["GIT_LFS_SKIP_SMUDGE"], "1");
        assert_eq!(env["GIT_LFS_SKIP_PUSH"], "1");
        assert_eq!(env.len(), 13);
        assert!(env["PATH"].split(':').all(|p| p.starts_with('/')));
        std::fs::write(temp.path().join("git-lfs"), "must never execute").unwrap();
        assert!(
            node.ok(temp.path(), &["--version"], None)
                .unwrap()
                .starts_with("git version ")
        );
    }

    #[test]
    fn missing_client_is_feature_specific_and_ordinary_git_still_works() {
        // A private trusted executable intentionally reports no LFS, independent of host tools.
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("git");
        // A child writes the script: a writable descriptor held by this multithreaded test
        // process can leak into another test's fork and make exec fail with ETXTBSY.
        let body = format!(
            "#!/bin/sh\ncase \" $* \" in *' lfs '*) exit 1;; esac\nexec '{}' \"$@\"\n",
            git_executable()
        );
        let written = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"",
                "sh",
            ])
            .arg(&body)
            .arg(&script)
            .status()
            .unwrap();
        assert!(written.success());
        let mut node = node(temp.path());
        node.git = script;
        let error = format!("{:#}", node.offline_lfs_version().unwrap_err());
        assert!(error.contains(MISSING_CLIENT), "{error}");
        node.ok(temp.path(), &["init", "--bare", "--quiet"], None)
            .unwrap();
        node.prepare_offline_lfs(temp.path()).unwrap();
        assert!(
            node.ok(temp.path(), &["rev-parse", "--is-bare-repository"], None)
                .is_ok()
        );
    }

    #[test]
    fn offline_lfs_shared_setup_and_clean_filters() {
        let Ok(runtime) = std::env::var("AQ_TEST_GIT_RUNTIME") else {
            eprintln!("real LFS fixture runs via AQ_TEST_GIT_RUNTIME and the image check");
            return;
        };
        use sha2::{Digest, Sha256};
        let temp = tempfile::tempdir().unwrap();
        let mut node = node(temp.path());
        node.git = Path::new(&runtime).join("bin/git");
        let repo = temp.path().join("shared.git");
        std::fs::create_dir(&repo).unwrap();
        node.ok(&repo, &["init", "--bare", "--quiet"], None)
            .unwrap();
        node.ok(&repo, &["config", "trusted.keep", "unchanged"], None)
            .unwrap();
        node.ok(
            &repo,
            &["config", "filter.arbitrary.clean", "exit 99"],
            None,
        )
        .unwrap();
        node.prepare_offline_lfs(&repo).unwrap();
        let config = std::fs::read(repo.join("config")).unwrap();
        node.prepare_offline_lfs(&repo).unwrap();
        assert_eq!(std::fs::read(repo.join("config")).unwrap(), config);
        assert_eq!(
            node.ok(&repo, &["config", "trusted.keep"], None).unwrap(),
            "unchanged"
        );
        let wt = temp.path().join("wt");
        node.ok(
            &repo,
            &[
                "worktree",
                "add",
                "--orphan",
                "-b",
                "fixture",
                wt.to_str().unwrap(),
            ],
            None,
        )
        .unwrap();
        std::fs::create_dir(wt.join("design")).unwrap();
        std::fs::write(
            wt.join("design/.gitattributes"),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n*.txt filter=arbitrary\n",
        )
        .unwrap();
        let payload: Vec<u8> = (0..256).map(|v| v as u8).cycle().take(1048576).collect();
        std::fs::write(wt.join("design/brand logo.bin"), &payload).unwrap();
        std::fs::write(wt.join("design/code.txt"), "plain").unwrap();
        node.ok(&wt, &["add", "--all"], None).unwrap();
        let expected = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{:x}\nsize {}",
            Sha256::digest(&payload),
            payload.len()
        );
        assert_eq!(
            node.ok(&wt, &["show", ":design/brand logo.bin"], None)
                .unwrap(),
            expected
        );
    }
}

#[cfg(test)]
mod checkpoint_tests;
#[cfg(test)]
mod preparation_tests;

#[cfg(test)]
mod test_exchange;

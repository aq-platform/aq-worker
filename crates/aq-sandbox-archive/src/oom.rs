//! The harness survives an out-of-memory kill in its sandbox. A memory limit makes the kernel
//! kill the process with the highest OOM score in the sandbox; this guard gives every process
//! below the harness the highest score, so a build that runs out of memory is killed and the
//! harness reads its failure. Raising a score needs no privilege, so it works the same under
//! rootful Docker and rootless Podman, where a container cannot lower its harness's score.

/// `runner` behind a guard that keeps the score of every process two or more levels below the
/// runner's shell at 1000. The runner's own children (the harness, its short helpers) keep
/// theirs. It rechecks every second until the runner's shell exits.
pub fn protect(runner: &str) -> String {
    format!("{GUARD}\n{runner}")
}

const GUARD: &str = r#"aq_oom_root=$$
( while kill -0 "$aq_oom_root" 2>/dev/null; do
    awk -v root="$aq_oom_root" '
      FNR == 1 { pid = "" }
      $1 == "Pid:" { pid = $2 }
      $1 == "PPid:" { parent[pid] = $2 }
      END {
        for (p in parent) {
          depth = 0; q = p
          while (q != root && (q in parent) && depth < 64) { q = parent[q]; depth++ }
          if (q == root && depth >= 2) print p
        }
      }' /proc/[0-9]*/status 2>/dev/null |
      while read -r p; do echo 1000 > "/proc/$p/oom_score_adj"; done 2>/dev/null
    sleep 1
  done ) </dev/null >/dev/null 2>&1 &"#;

#[cfg(test)]
mod tests {
    /// A harness's child is raised to the highest score; the harness keeps its own.
    #[test]
    fn processes_below_the_harness_get_the_highest_oom_score() {
        let own = std::fs::read_to_string("/proc/self/oom_score_adj").unwrap();
        if own.trim() == "1000" {
            return; // Nothing can be raised above it here.
        }
        let dir = tempfile::tempdir().unwrap();
        // The harness waits for its child, which waits until it is raised (or gives up).
        let runner = r#"bash -c '
bash -c "for i in \$(seq 600); do read a < /proc/self/oom_score_adj; [ \"\$a\" = 1000 ] && break; sleep 0.1; done; echo \$a > child"
read h < /proc/self/oom_score_adj; echo $h > harness'
rc=$?
exit "$rc""#;
        let status = std::process::Command::new("bash")
            .args(["-c", &super::protect(runner)])
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(read("child").trim(), "1000");
        assert_eq!(read("harness").trim(), own.trim());
    }
}

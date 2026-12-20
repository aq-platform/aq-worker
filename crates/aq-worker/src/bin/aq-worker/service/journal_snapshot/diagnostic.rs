//! A separate diagnostic cannot use the daemon's offer gate. It may report
//! only a stable empty poll. This observation never authorizes a release.
use super::*;

fn lock_id(file: &fs::File) -> Result<String> {
    let m = file.metadata()?;
    Ok(format!(
        "{:02x}:{:02x}:{}",
        libc::major(m.dev()),
        libc::minor(m.dev()),
        m.ino()
    ))
}

// Native admission holds the current state directory and its journal until
// it stops polling. Require both exclusive locks in the same running worker.
// /proc/locks is not used: it is read in page-sized chunks by list position,
// so locks other processes take or drop between chunks hide or repeat a
// held entry. /proc and fdinfo directories are walked by pid and fd number,
// and each fdinfo file is one snapshot, so a held descriptor is always seen.
fn writer(root: &fs::File, journal: &fs::File) -> Result<u32> {
    let keys = [lock_id(root)?, lock_id(journal)?];
    let this = fs::metadata("/proc/self/exe")?;
    let same_exe = |proc: &Path| {
        fs::metadata(proc.join("exe")).is_ok_and(|m| m.dev() == this.dev() && m.ino() == this.ino())
    };
    let mut holders = [None, None];
    for entry in fs::read_dir("/proc")? {
        let proc = entry?.path();
        let Some(pid) = proc
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == std::process::id() || !same_exe(&proc) {
            continue;
        }
        // Processes and descriptors may close during the walk; a holder keeps its own.
        let Ok(fds) = fs::read_dir(proc.join("fdinfo")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(info) = fs::read_to_string(fd.path()) else {
                continue;
            };
            for line in info.lines().filter_map(|l| l.strip_prefix("lock:")) {
                let mut fields = line.split_whitespace().skip(1);
                if fields.next() != Some("FLOCK")
                    || fields.next() != Some("ADVISORY")
                    || fields.next() != Some("WRITE")
                {
                    continue;
                }
                let holder = fields.next();
                let locked = fields.next();
                let Some(index) = keys.iter().position(|key| Some(key.as_str()) == locked) else {
                    continue;
                };
                let holder = holder.context("missing holder")?.parse::<u32>()?;
                // A shared description shows the same lock in every process holding it.
                ensure!(
                    holders[index].is_none_or(|h| h == holder),
                    "ambiguous writer"
                );
                holders[index] = Some(holder);
            }
        }
    }
    let pid = holders[0].context("slot owner absent")?;
    ensure!(
        pid != std::process::id() && holders[1] == Some(pid),
        "different writers"
    );
    let proc = Path::new("/proc").join(pid.to_string());
    ensure!(
        fs::metadata(&proc)?.uid() == unsafe { libc::geteuid() },
        "worker user mismatch"
    );
    ensure!(same_exe(&proc), "worker executable mismatch");
    Ok(pid)
}

pub(in crate::service) fn observe_poll(
    current: &Path,
    node: Uuid,
    original_boot: Uuid,
) -> Result<()> {
    let open = |path: &Path| {
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
    };
    ensure!(current.canonicalize()? == current, "invalid current path");
    let root = open(current)?;
    check_state_root(current, &root)?;
    let path = current.join("journal");
    let journal = open(&path)?;
    let before = writer(&root, &journal)?;
    let registration = idle_registration(&path, &journal, node)?;
    ensure!(
        registration != original_boot,
        "still on original registration"
    );
    ensure!(writer(&root, &journal)? == before, "worker changed");
    check_state_root(current, &root)?;
    Ok(())
}

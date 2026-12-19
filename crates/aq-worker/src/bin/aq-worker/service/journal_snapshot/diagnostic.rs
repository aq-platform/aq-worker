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
fn writer(root: &fs::File, journal: &fs::File) -> Result<u32> {
    const LIMIT: u64 = 1 << 20;
    let mut table = String::new();
    fs::File::open("/proc/locks")?
        .take(LIMIT + 1)
        .read_to_string(&mut table)?;
    ensure!(table.len() <= LIMIT as usize, "lock table bound");
    let keys = [lock_id(root)?, lock_id(journal)?];
    let mut holders = [None, None];
    for line in table.lines() {
        let mut fields = line.split_whitespace().skip(1);
        if fields.next() != Some("FLOCK")
            || fields.next() != Some("ADVISORY")
            || fields.next() != Some("WRITE")
        {
            continue;
        }
        let pid = fields.next();
        let locked = fields.next();
        let Some(index) = keys.iter().position(|key| Some(key.as_str()) == locked) else {
            continue;
        };
        ensure!(holders[index].is_none(), "ambiguous writer");
        holders[index] = Some(pid.context("missing holder")?.parse::<u32>()?);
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
    let owner = fs::metadata(proc.join("exe"))?;
    let this = fs::metadata("/proc/self/exe")?;
    ensure!(
        owner.dev() == this.dev() && owner.ino() == this.ino(),
        "worker executable mismatch"
    );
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

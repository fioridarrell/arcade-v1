//! A quick look at the drive a chain will go on (docs/INITSYNC.md, "The default"): does the disk
//! spin, and how many small random reads and how many MB/s in a row does it give right now. The
//! init-or-plain choice for a new install (crate::initauto) reads it.
//!
//! Short and gentle: a temp file of at most PROBE_FILE bytes is written in the folder the chain
//! will use (and removed straight after), then single 4 KiB reads at random places in it for at
//! most READ_FOR, one at a time, with the page cache bypassed (O_DIRECT, else posix_fadvise
//! DONTNEED) so memory can't pass for a fast disk; then a short read in a row. The whole probe
//! takes under about 3 s. One probe runs at a time, and the answer is kept per device for the
//! life of the process (a failed one for FAILED_FOR). It never fails an install: anything it
//! can't measure is None.
//!
//! Whether the disk spins comes from Linux's /sys/block/<disk>/queue/rotational, with a partition
//! resolved to its disk, device-mapper and md volumes (LVM, LUKS, RAID) to the disks under them
//! (spinning if any of them spins), a loop device to the disk its file is on, and btrfs (whose
//! files show an anonymous device) through its mount's source in /proc/self/mountinfo. On a
//! virtual machine the flag says nothing (virtio disks often say "spinning" on SSD storage), so
//! there it is left unknown and only the timed reads count.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The most the probe writes: 64 MB, in 1 MB pieces, fewer if the drive is slow (WRITE_FOR).
pub const PROBE_FILE: u64 = 64 << 20;
const CHUNK: usize = 1 << 20;
/// Writing stops after this long (at least MIN_FILE is written, so the reads have room; it is
/// synced every MIN_FILE, so a slow disk overshoots by one sync at most). A busy 8 TB HDD wrote
/// ~10 MB/s here (2026-11-25), so it stops at 8 or 16 MB.
const WRITE_FOR: Duration = Duration::from_millis(1200);
const MIN_FILE: u64 = 8 << 20;
/// Random reads for this long, or MAX_READS of them, whichever comes first.
const READ_FOR: Duration = Duration::from_millis(1000);
const MAX_READS: u32 = 20_000;
/// The read in a row: at most this long.
const SEQ_FOR: Duration = Duration::from_millis(500);
/// One random read: 4 KiB at a 4 KiB boundary (what O_DIRECT needs on every common filesystem).
const BLOCK: usize = 4096;
/// A fresh measurement (`chains.probe` fresh) of the same device at most this often.
const FRESH_EVERY: u64 = 60;

/// What the probe saw. Every measurement is None when it couldn't be made.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Probe {
    /// The disk under the folder ("sdb", "nvme0n1", "dm-0"), when sysfs names it.
    pub disk: Option<String>,
    /// /sys/block/<disk>/queue/rotational (None on a virtual machine, or when not found).
    pub rotational: Option<bool>,
    /// Random 4 KiB reads per second, one at a time (queue depth 1), cache bypassed.
    pub reads_per_s: Option<f64>,
    /// Reading the temp file in a row, MB/s.
    pub seq_mb_s: Option<f64>,
    /// Writing the temp file and syncing it, MB/s.
    pub write_mb_s: Option<f64>,
    /// MB written for the test (at most PROBE_FILE).
    pub file_mb: u64,
    /// Whether the reads bypassed the page cache with O_DIRECT (false: posix_fadvise DONTNEED).
    pub direct: bool,
    /// Whether this is a virtual machine (the rotational flag is then not trusted).
    pub virtual_machine: bool,
    pub took_ms: u64,
    /// When it was measured (unix seconds).
    pub at: u64,
    /// What went wrong, when something did.
    pub note: Option<String>,
}

impl Probe {
    pub fn to_json(&self) -> serde_json::Value {
        let r1 = |x: Option<f64>| x.map(|v| (v * 10.0).round() / 10.0);
        serde_json::json!({
            "disk": self.disk, "rotational": self.rotational, "reads_per_s": r1(self.reads_per_s).map(|v| v.round()),
            "seq_mb_s": r1(self.seq_mb_s), "write_mb_s": r1(self.write_mb_s), "file_mb": self.file_mb, "direct": self.direct,
            "virtual_machine": self.virtual_machine, "took_ms": self.took_ms, "at": self.at, "note": self.note,
        })
    }
}

/// Probes kept per device (st_dev), and devices being probed in the background.
static CACHE: Mutex<Option<HashMap<u64, Probe>>> = Mutex::new(None);
static PENDING: Mutex<Option<HashSet<u64>>> = Mutex::new(None);
/// One probe at a time: two at once on the same disk would measure each other.
static ONE: Mutex<()> = Mutex::new(());

/// The folder itself, or the nearest folder above it that exists (a chain's folder is made only
/// when it is installed).
pub fn existing(dir: &Path) -> Option<PathBuf> {
    let mut d = dir.to_path_buf();
    loop {
        if d.is_dir() {
            return Some(d);
        }
        if !d.pop() {
            return None;
        }
    }
}

/// A failed probe (no timed reads: the folder couldn't be written yet, say) is kept this long
/// only, then tried again; a measured one is kept until the process ends.
const FAILED_FOR: u64 = 600;

fn usable(p: &Probe) -> bool {
    p.reads_per_s.is_some() || now().saturating_sub(p.at) < FAILED_FOR
}

/// The probe kept for the device `dir` is on, if any (never measures: chains.list asks this).
pub fn cached(dir: &Path) -> Option<Probe> {
    let dev = dev_of(&existing(dir)?)?;
    CACHE.lock().unwrap().as_ref()?.get(&dev).filter(|p| usable(p)).cloned()
}

/// The probe for the device `dir` is on: the one kept, else measured now (up to about 3 s).
/// `fresh`: measure again unless the kept one is under a minute old.
pub fn probe(dir: &Path, fresh: bool) -> Probe {
    let Some(d) = existing(dir) else {
        return Probe { note: Some(format!("no folder at or above {}", dir.display())), at: now(), ..Default::default() };
    };
    let dev = dev_of(&d);
    let kept = |fresh: bool| {
        let c = CACHE.lock().unwrap();
        dev.and_then(|v| c.as_ref()?.get(&v).cloned()).filter(|p| usable(p) && (!fresh || now().saturating_sub(p.at) < FRESH_EVERY))
    };
    if let Some(p) = kept(fresh) {
        return p;
    }
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    // Another caller may have measured it while this one waited (fresh: within the minute).
    if let Some(p) = kept(fresh) {
        return p;
    }
    let p = measure(&d);
    if let Some(v) = dev {
        CACHE.lock().unwrap().get_or_insert_with(HashMap::new).insert(v, p.clone());
    }
    p
}

/// Probe the device `dir` is on in the background, unless it is kept or being probed already
/// (chains.list: its answer stays quick, and the next one has the probe).
pub fn probe_soon(dir: &Path) {
    let Some(d) = existing(dir) else { return };
    let Some(dev) = dev_of(&d) else { return };
    if CACHE.lock().unwrap().as_ref().is_some_and(|c| c.contains_key(&dev)) {
        return;
    }
    if !PENDING.lock().unwrap().get_or_insert_with(HashSet::new).insert(dev) {
        return;
    }
    let _ = std::thread::Builder::new().name("disk probe".into()).spawn(move || {
        let _ = probe(&d, false);
        if let Some(s) = PENDING.lock().unwrap().as_mut() {
            s.remove(&dev);
        }
    });
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(unix)]
fn dev_of(p: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).ok().map(|m| m.dev())
}

#[cfg(not(unix))]
fn dev_of(_: &Path) -> Option<u64> {
    None
}

/// One probe of the folder `dir` (which exists).
fn measure(dir: &Path) -> Probe {
    let t0 = Instant::now();
    let mut p = Probe { at: now(), ..Default::default() };
    #[cfg(target_os = "linux")]
    {
        p.virtual_machine = sysfs::virtual_machine(Path::new("/"));
        if let Some(dev) = dev_of(dir) {
            let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
            if let Some(disk) = sysfs::disk_of(Path::new("/sys"), dev, &mountinfo, &rdev_of) {
                p.disk = disk.file_name().map(|n| n.to_string_lossy().into_owned());
                if !p.virtual_machine {
                    p.rotational = sysfs::rotational(Path::new("/sys"), &disk, 0, &dev_of);
                }
            }
        }
        if let Err(e) = timed(dir, &mut p) {
            p.note = Some(e);
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
        p.note = Some("the disk probe runs on Linux only".into());
    }
    p.took_ms = t0.elapsed().as_millis() as u64;
    p
}

#[cfg(unix)]
fn rdev_of(p: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).ok().map(|m| m.rdev())
}

/// A small, quick pseudo-random sequence (xorshift64*): the read offsets and the test bytes.
struct Rng(u64);

impl Rng {
    fn new() -> Rng {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
        Rng((t ^ 0x9E37_79B9_7F4A_7C15 ^ ((std::process::id() as u64) << 32)) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

/// The temp file goes, whatever happens.
struct Remove(PathBuf);

impl Drop for Remove {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A buffer of `len` bytes at a BLOCK boundary (O_DIRECT reads need one), inside `v`.
fn aligned(v: &mut Vec<u8>, len: usize) -> &mut [u8] {
    v.resize(len + BLOCK, 0);
    let off = (BLOCK - (v.as_ptr() as usize % BLOCK)) % BLOCK;
    &mut v[off..off + len]
}

/// Write, sync and read back a temp file in `dir`: write MB/s, random reads/s, MB/s in a row.
#[cfg(target_os = "linux")]
fn timed(dir: &Path, p: &mut Probe) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{FileExt, OpenOptionsExt};
    use std::os::unix::io::AsRawFd;
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let path = dir.join(format!(".arcade-probe-{}-{}.tmp", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let _gone = Remove(path.clone());
    let mut rng = Rng::new();
    // Bytes that don't compress or dedupe, so a filesystem or a VPS's storage can't skip them.
    let mut buf: Vec<u8> = (0..CHUNK / 8).flat_map(|_| rng.next().to_le_bytes()).collect();
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&path).map_err(|e| format!("can't write a test file in {}: {e}", dir.display()))?;
    let t = Instant::now();
    let mut written = 0u64;
    while written < PROBE_FILE && (written < MIN_FILE || t.elapsed() < WRITE_FOR) {
        buf[..8].copy_from_slice(&rng.next().to_le_bytes());
        f.write_all(&buf).map_err(|e| format!("writing the test file: {e}"))?;
        written += CHUNK as u64;
        // Synced every MIN_FILE: a slow disk then stops writing soon after WRITE_FOR, instead
        // of 64 MB of cached writes taking many seconds to sync at the end.
        if written.is_multiple_of(MIN_FILE) {
            f.sync_data().map_err(|e| format!("syncing the test file: {e}"))?;
        }
    }
    f.sync_data().map_err(|e| format!("syncing the test file: {e}"))?;
    let took = t.elapsed().as_secs_f64().max(1e-6);
    p.file_mb = written >> 20;
    p.write_mb_s = Some(written as f64 / 1e6 / took);
    drop(f);
    // Reads: O_DIRECT where the filesystem takes it, else the cached pages dropped first and
    // read-ahead off. Either way the page cache can't answer.
    let plain = || std::fs::File::open(&path).map_err(|e| format!("reading the test file: {e}"));
    let (mut r, mut direct) = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECT).open(&path) {
        Ok(f) => (f, true),
        Err(_) => (plain()?, false),
    };
    let forget = |f: &std::fs::File| unsafe {
        libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
        libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_RANDOM);
    };
    forget(&r);
    let mut store = Vec::new();
    let blocks = written / BLOCK as u64;
    let mut reads = 0u32;
    let t = Instant::now();
    while reads < MAX_READS && t.elapsed() < READ_FOR {
        let at = rng.next() % blocks * BLOCK as u64;
        let b = aligned(&mut store, BLOCK);
        if let Err(e) = r.read_exact_at(b, at) {
            // Some filesystems open with O_DIRECT but refuse the read: once, without it.
            if direct && reads == 0 {
                r = plain()?;
                direct = false;
                forget(&r);
                continue;
            }
            return Err(format!("reading the test file: {e}"));
        }
        reads += 1;
    }
    p.direct = direct;
    p.reads_per_s = Some(reads as f64 / t.elapsed().as_secs_f64().max(1e-6));
    // In a row, from the start, 1 MB at a time (the random reads touched few of these blocks).
    if !direct {
        forget(&r);
        unsafe { libc::posix_fadvise(r.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL) };
    }
    let (mut got, t) = (0u64, Instant::now());
    while got < written && t.elapsed() < SEQ_FOR {
        let b = aligned(&mut store, CHUNK);
        match r.read_at(b, got) {
            Ok(0) => break,
            Ok(n) => got += n as u64,
            Err(e) => return Err(format!("reading the test file in a row: {e}")),
        }
    }
    p.seq_mb_s = (got > 0).then(|| got as f64 / 1e6 / t.elapsed().as_secs_f64().max(1e-6));
    Ok(())
}

/// Linux's sysfs and mount table, read from a root given (tests use a made-up one).
pub mod sysfs {
    use std::path::{Path, PathBuf};

    /// st_dev's major and minor numbers (glibc's encoding).
    pub fn split_dev(dev: u64) -> (u64, u64) {
        let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
        let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
        (major, minor)
    }

    /// The block device folder for major:minor (/sys/dev/block/M:m, followed to /sys/devices/...).
    fn block_dir(sys: &Path, major: u64, minor: u64) -> Option<PathBuf> {
        std::fs::canonicalize(sys.join("dev/block").join(format!("{major}:{minor}"))).ok()
    }

    /// A partition's disk (the folder above it); a whole disk is itself.
    fn whole(d: PathBuf) -> PathBuf {
        if d.join("partition").exists() {
            d.parent().map(Path::to_path_buf).unwrap_or(d)
        } else {
            d
        }
    }

    /// The source device of the mount whose device number is major:minor, from mountinfo
    /// ("36 35 0:31 / /mnt rw - btrfs /dev/sda2 rw"): btrfs files carry an anonymous device.
    pub fn mount_source(mountinfo: &str, major: u64, minor: u64) -> Option<String> {
        let want = format!("{major}:{minor}");
        mountinfo.lines().find_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.get(2) != Some(&want.as_str()) {
                return None;
            }
            let dash = f.iter().position(|x| *x == "-")?;
            f.get(dash + 2).filter(|s| s.starts_with("/dev/")).map(|s| s.replace("\\040", " "))
        })
    }

    /// The disk (a sysfs folder) holding device `dev`: through its partition, or through the
    /// mount's source device for btrfs. `rdev_of` gives a device file's device number.
    pub fn disk_of(sys: &Path, dev: u64, mountinfo: &str, rdev_of: &dyn Fn(&Path) -> Option<u64>) -> Option<PathBuf> {
        let (ma, mi) = split_dev(dev);
        if let Some(d) = block_dir(sys, ma, mi) {
            return Some(whole(d));
        }
        let src = mount_source(mountinfo, ma, mi)?;
        let (ma, mi) = split_dev(rdev_of(Path::new(&src))?);
        block_dir(sys, ma, mi).map(whole)
    }

    /// Whether the disk at sysfs folder `d` spins: queue/rotational; for device-mapper or md
    /// (folder slaves/), spinning if any disk under it spins, not if none does; for a loop
    /// device, the disk its backing file is on (`dev_of`). None when it can't be told.
    pub fn rotational(sys: &Path, d: &Path, depth: u8, dev_of: &dyn Fn(&Path) -> Option<u64>) -> Option<bool> {
        if depth > 6 {
            return None;
        }
        let mut slaves: Vec<String> = std::fs::read_dir(d.join("slaves")).map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
        slaves.sort();
        if !slaves.is_empty() {
            let under: Vec<Option<bool>> = slaves
                .iter()
                .map(|s| std::fs::canonicalize(sys.join("class/block").join(s)).ok().map(whole).and_then(|x| rotational(sys, &x, depth + 1, dev_of)))
                .collect();
            if under.contains(&Some(true)) {
                return Some(true);
            }
            return under.iter().all(|x| *x == Some(false)).then_some(false);
        }
        if let Ok(file) = std::fs::read_to_string(d.join("loop/backing_file")) {
            let (ma, mi) = split_dev(dev_of(Path::new(file.trim()))?);
            let under = whole(block_dir(sys, ma, mi)?);
            return rotational(sys, &under, depth + 1, dev_of);
        }
        match std::fs::read_to_string(d.join("queue/rotational")).ok()?.trim() {
            "1" => Some(true),
            "0" => Some(false),
            _ => None,
        }
    }

    /// Whether this is a virtual machine: the CPU flags say "hypervisor", or the board is a
    /// known virtual one (read from `root`/proc and `root`/sys).
    pub fn virtual_machine(root: &Path) -> bool {
        let cpu = std::fs::read_to_string(root.join("proc/cpuinfo")).unwrap_or_default();
        if cpu.lines().any(|l| l.starts_with("flags") && l.split_whitespace().any(|w| w == "hypervisor")) {
            return true;
        }
        let vendor = std::fs::read_to_string(root.join("sys/class/dmi/id/sys_vendor")).unwrap_or_default().to_ascii_lowercase();
        ["qemu", "kvm", "vmware", "virtualbox", "innotek", "xen", "microsoft corporation", "amazon ec2", "google", "digitalocean", "hetzner", "openstack"]
            .iter()
            .any(|v| vendor.contains(v))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::sysfs::*;
    use super::*;
    use std::os::unix::fs::symlink;

    /// A made-up /sys: dev/block/M:m links into devices/, class/block/<name> links too.
    struct FakeSys(tempfile::TempDir);

    impl FakeSys {
        fn new() -> FakeSys {
            let t = tempfile::tempdir().unwrap();
            for d in ["dev/block", "class/block", "devices"] {
                std::fs::create_dir_all(t.path().join(d)).unwrap();
            }
            FakeSys(t)
        }
        fn root(&self) -> &Path {
            self.0.path()
        }
        /// A device at devices/<path> (a partition when `part`), major:minor, rotational flag.
        fn dev(&self, path: &str, mm: (u64, u64), part: bool, rot: Option<&str>) -> PathBuf {
            let d = self.root().join("devices").join(path);
            std::fs::create_dir_all(&d).unwrap();
            if part {
                std::fs::write(d.join("partition"), "1\n").unwrap();
            }
            if let Some(r) = rot {
                std::fs::create_dir_all(d.join("queue")).unwrap();
                std::fs::write(d.join("queue/rotational"), format!("{r}\n")).unwrap();
            }
            symlink(&d, self.root().join("dev/block").join(format!("{}:{}", mm.0, mm.1))).unwrap();
            let name = d.file_name().unwrap().to_owned();
            symlink(&d, self.root().join("class/block").join(name)).unwrap();
            d
        }
        fn slave(&self, of: &Path, name: &str) {
            std::fs::create_dir_all(of.join("slaves")).unwrap();
            std::fs::write(of.join("slaves").join(name), "").unwrap();
        }
    }

    fn mk(major: u64, minor: u64) -> u64 {
        ((major & 0xfff) << 8) | ((major & !0xfff) << 32) | (minor & 0xff) | ((minor & !0xff) << 12)
    }

    fn none(_: &Path) -> Option<u64> {
        None
    }

    #[test]
    fn device_numbers_split_as_glibc_makes_them() {
        assert_eq!(split_dev(mk(8, 17)), (8, 17));
        assert_eq!(split_dev(mk(259, 3)), (259, 3));
        assert_eq!(split_dev(mk(252, 0)), (252, 0));
        assert_eq!(split_dev(mk(4095, 1_000_000)), (4095, 1_000_000));
        assert_eq!(split_dev(0x811), (8, 17), "the old 16-bit form");
    }

    #[test]
    fn a_partition_resolves_to_its_disk_and_its_flag() {
        let s = FakeSys::new();
        s.dev("pci0/ata3/block/sdb", (8, 16), false, Some("1"));
        s.dev("pci0/ata3/block/sdb/sdb1", (8, 17), true, None);
        s.dev("pci0/nvme/nvme0/nvme0n1", (259, 0), false, Some("0"));
        s.dev("pci0/nvme/nvme0/nvme0n1/nvme0n1p2", (259, 2), true, None);
        let disk = disk_of(s.root(), mk(8, 17), "", &none).unwrap();
        assert!(disk.ends_with("sdb"), "{disk:?}");
        assert_eq!(rotational(s.root(), &disk, 0, &none), Some(true));
        let nv = disk_of(s.root(), mk(259, 2), "", &none).unwrap();
        assert!(nv.ends_with("nvme0n1"));
        assert_eq!(rotational(s.root(), &nv, 0, &none), Some(false));
        assert_eq!(disk_of(s.root(), mk(9, 9), "", &none), None, "not in sysfs, no mount: unknown");
    }

    #[test]
    fn lvm_and_raid_look_at_the_disks_under_them() {
        let s = FakeSys::new();
        s.dev("pci0/ata1/block/sda", (8, 0), false, Some("0"));
        s.dev("pci0/ata1/block/sda/sda2", (8, 2), true, None);
        s.dev("pci0/ata3/block/sdb", (8, 16), false, Some("1"));
        // LVM on the SSD's partition: dm-0 reports 0 itself, its slave decides anyway.
        let dm0 = s.dev("virtual/block/dm-0", (252, 0), false, Some("0"));
        s.slave(&dm0, "sda2");
        let d = disk_of(s.root(), mk(252, 0), "", &none).unwrap();
        assert_eq!(rotational(s.root(), &d, 0, &none), Some(false));
        // A volume over an SSD and a spinning disk: spinning.
        let md = s.dev("virtual/block/md0", (9, 0), false, Some("0"));
        s.slave(&md, "sda2");
        s.slave(&md, "sdb");
        assert_eq!(rotational(s.root(), &md, 0, &none), Some(true));
        // A slave sysfs can't place: unknown, not "SSD".
        let dm1 = s.dev("virtual/block/dm-1", (252, 1), false, Some("0"));
        s.slave(&dm1, "sda2");
        s.slave(&dm1, "sdz");
        assert_eq!(rotational(s.root(), &dm1, 0, &none), None);
    }

    #[test]
    fn a_loop_device_follows_its_file_and_btrfs_its_mount() {
        let s = FakeSys::new();
        s.dev("pci0/ata3/block/sdb", (8, 16), false, Some("1"));
        s.dev("pci0/ata3/block/sdb/sdb1", (8, 17), true, None);
        let lp = s.dev("virtual/block/loop3", (7, 3), false, Some("0"));
        std::fs::create_dir_all(lp.join("loop")).unwrap();
        std::fs::write(lp.join("loop/backing_file"), "/mnt/hdd/disk.img\n").unwrap();
        let on_sdb1 = |p: &Path| (p == Path::new("/mnt/hdd/disk.img")).then_some(mk(8, 17));
        assert_eq!(rotational(s.root(), &lp, 0, &on_sdb1), Some(true));
        assert_eq!(rotational(s.root(), &lp, 0, &none), None, "its file not found: unknown");
        // btrfs: the file's device is anonymous (0:44); the mount's source names the partition.
        let mi = "29 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw\n\
                  44 29 0:44 / /mnt/data rw,relatime shared:9 - btrfs /dev/sdb1 rw,space_cache\n";
        assert_eq!(mount_source(mi, 0, 44).as_deref(), Some("/dev/sdb1"));
        assert_eq!(mount_source(mi, 0, 45), None);
        let rdev = |p: &Path| (p == Path::new("/dev/sdb1")).then_some(mk(8, 17));
        let d = disk_of(s.root(), mk(0, 44), mi, &rdev).unwrap();
        assert!(d.ends_with("sdb"));
        // ZFS: the source is a pool, not a device: unknown.
        assert_eq!(mount_source("50 29 0:50 / /tank rw - zfs tank/data rw\n", 0, 50), None);
    }

    #[test]
    fn a_virtual_machine_is_told_by_its_cpu_flags_or_board() {
        let t = tempfile::tempdir().unwrap();
        assert!(!virtual_machine(t.path()), "nothing readable: not known to be virtual");
        std::fs::create_dir_all(t.path().join("proc")).unwrap();
        std::fs::write(t.path().join("proc/cpuinfo"), "processor : 0\nflags : fpu vme sse2 hypervisor avx\n").unwrap();
        assert!(virtual_machine(t.path()));
        std::fs::write(t.path().join("proc/cpuinfo"), "flags : fpu vme sse2 avx\n").unwrap();
        assert!(!virtual_machine(t.path()));
        std::fs::create_dir_all(t.path().join("sys/class/dmi/id")).unwrap();
        std::fs::write(t.path().join("sys/class/dmi/id/sys_vendor"), "QEMU\n").unwrap();
        assert!(virtual_machine(t.path()));
    }

    /// The real probe in a temp folder: never an error out, the temp file gone, the numbers
    /// there (where the filesystem lets it write), and kept per device.
    #[test]
    fn the_probe_measures_cleans_up_and_is_kept() {
        let t = tempfile::tempdir().unwrap();
        let p = probe(&t.path().join("not/made/yet"), false);
        assert!(p.took_ms < 10_000, "{p:?}");
        assert!(std::fs::read_dir(t.path()).unwrap().next().is_none(), "the test file is removed");
        #[cfg(target_os = "linux")]
        {
            assert!(p.note.is_none(), "{p:?}");
            assert!(p.reads_per_s.unwrap() > 0.0 && p.write_mb_s.unwrap() > 0.0 && p.file_mb >= 8, "{p:?}");
            assert_eq!(cached(t.path()).as_ref(), Some(&p), "kept for the device");
            assert_eq!(probe(t.path(), false), p, "asked again: the kept one");
        }
        let j = p.to_json();
        assert!(j.get("reads_per_s").is_some() && j.get("rotational").is_some());
        // A folder that can't be written: no error, a note, no numbers.
        let gone = probe(Path::new("/proc/arcade-probe-nowhere"), true);
        assert!(gone.reads_per_s.is_none());
    }
}

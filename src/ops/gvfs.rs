//! GVfs shares exposed by gvfsd-fuse (`$XDG_RUNTIME_DIR/gvfs/smb-share:…`).
//!
//! When a server stops answering, or gvfsd-fuse itself hangs, every access to the share's
//! folder blocks for good. Before a share is listed or written to, [`check`] asks it with a
//! timeout on a separate thread. While such a question is still unanswered, later checks
//! of that share fail at once instead of piling up more stuck threads.
//!
//! On Windows the same machinery guards UNC paths (`\\server\share`): there is no fuse
//! layer to hang, but a dead server blocks the redirector just as hard, and the
//! server+share prefix is the share root everything below caches on.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

/// How long a share may take to answer before it counts as not responding.
pub const TIMEOUT: Duration = Duration::from_secs(8);

pub fn fuse_root() -> PathBuf {
    gtk::glib::user_runtime_dir().join("gvfs")
}

/// Whether `p` lies on a GVfs share exposed by gvfsd-fuse.
#[cfg(unix)]
pub fn is_gvfs_path(p: &Path) -> bool {
    p.starts_with(fuse_root()) || p.starts_with(gtk::glib::home_dir().join(".gvfs"))
}

/// Whether `p` is on a network share: a UNC path with both a server and a share. Windows
/// has no FUSE layer, but a dead server blocks the path just the same, so the checks,
/// free-space caches and staging rules below work on UNC paths exactly as on GVfs folders.
#[cfg(windows)]
pub fn is_gvfs_path(p: &Path) -> bool {
    unc_parts(p).is_some()
}

/// `\\server\share` for a path on a UNC share (the prefix Windows itself parses out).
#[cfg(windows)]
fn unc_parts(p: &Path) -> Option<(std::path::PathBuf, std::ffi::OsString, std::ffi::OsString)> {
    match p.components().next()? {
        std::path::Component::Prefix(pc) => match pc.kind() {
            std::path::Prefix::UNC(server, prefix) if !server.is_empty() && !prefix.is_empty() => Some((pc.as_os_str().into(), server.to_os_string(), prefix.to_os_string())),
            _ => None,
        },
        _ => None,
    }
}

/// The share's top folder (`…/gvfs/smb-share:server=…,share=…`) for a path on it.
#[cfg(unix)]
pub fn share_root(p: &Path) -> Option<PathBuf> {
    for base in [fuse_root(), gtk::glib::home_dir().join(".gvfs")] {
        if let Ok(rest) = p.strip_prefix(&base) {
            return rest.components().next().map(|c| base.join(c));
        }
    }
    None
}

/// The share's top folder (`\\server\share`) for a path on a UNC share.
#[cfg(windows)]
pub fn share_root(p: &Path) -> Option<PathBuf> {
    unc_parts(p).map(|(root, ..)| root)
}

/// A readable name for the share: `share on server` for SMB, `user@host` over SSH, the
/// device's name for a phone, else its folder name.
#[cfg(unix)]
pub fn share_name(root: &Path) -> String {
    if let Some((_, name, _)) = crate::devices::named_root(root).filter(|(r, ..)| r == root) {
        return name;
    }
    let dir = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let field = |key: &str| dir.split([':', ',']).find_map(|kv| kv.strip_prefix(key).map(str::to_string));
    match (field("share="), field("server=")) {
        (Some(share), Some(server)) => format!("{share} on {server}"),
        // SSH: `sftp:host=pi,user=me` reads as me@pi.
        _ if dir.starts_with("sftp:") => match (field("host="), field("user=")) {
            (Some(host), Some(user)) => format!("{user}@{host}"),
            (Some(host), None) => host,
            _ => dir,
        },
        _ => dir,
    }
}

/// The same name for a UNC share: `share on server` (phones are MTP, never a path here).
#[cfg(windows)]
pub fn share_name(root: &Path) -> String {
    match unc_parts(root) {
        Some((_, server, share)) => format!("{} on {}", share.to_string_lossy(), server.to_string_lossy()),
        None => root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
    }
}

/// The error of a share that did not answer in time.
#[derive(Debug)]
pub struct NotResponding {
    pub root: PathBuf,
}

impl std::fmt::Display for NotResponding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "“{}” is not responding.", share_name(&self.root))
    }
}

impl std::error::Error for NotResponding {}

/// The error [`check`] gives for a share that did not answer.
pub fn not_responding(root: PathBuf) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, NotResponding { root })
}

/// The share behind a "not responding" error from [`check`].
pub fn not_responding_share(e: &io::Error) -> Option<PathBuf> {
    e.get_ref()?.downcast_ref::<NotResponding>().map(|n| n.root.clone())
}

#[derive(Default)]
struct Share {
    /// A probe thread is currently running on this share (with its generation).
    in_flight: Option<u64>,
    /// The in-flight probe has already timed out and is still stuck: fail later callers fast.
    hung: bool,
    generation: u64,
    free: Option<(u64, Instant)>,
    free_pending: bool,
}

static SHARES: Mutex<Option<HashMap<PathBuf, Share>>> = Mutex::new(None);
static WAIT: Condvar = Condvar::new();

fn with_share<T>(root: &Path, f: impl FnOnce(&mut Share) -> T) -> T {
    let mut all = SHARES.lock().unwrap();
    f(all.get_or_insert_with(HashMap::new).entry(root.to_path_buf()).or_default())
}

/// Asks the share holding `p` whether `p` is there, waiting at most `timeout`. Paths not on
/// a GVfs share pass at once. Errors: the file system's own, or a [`NotResponding`] one
/// (see [`not_responding_share`]).
pub fn check(p: &Path, timeout: Duration) -> io::Result<()> {
    check_with(p, timeout, |p| std::fs::metadata(p).map(|_| ()))
}

fn check_with(p: &Path, timeout: Duration, probe: impl FnOnce(&Path) -> io::Result<()> + Send + 'static) -> io::Result<()> {
    let Some(root) = share_root(p) else { return Ok(()) };
    let deadline = Instant::now() + timeout;
    let generation = {
        let mut all = SHARES.lock().unwrap();
        loop {
            let s = all.get_or_insert_with(HashMap::new).entry(root.clone()).or_default();
            if s.hung {
                return Err(not_responding(root));
            }
            if s.in_flight.is_none() {
                s.generation += 1;
                s.in_flight = Some(s.generation);
                s.hung = false;
                break s.generation;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(not_responding(root));
            }
            all = WAIT.wait_timeout(all, remaining).unwrap().0;
        }
    };
    let (tx, rx) = mpsc::channel();
    let (path, r2) = (p.to_path_buf(), root.clone());
    if let Err(err) = std::thread::Builder::new().name("fb-share-probe".into()).spawn(move || {
        let res = probe(&path);
        with_share(&r2, |s| {
            if s.in_flight == Some(generation) {
                s.in_flight = None;
                s.hung = false;
                WAIT.notify_all();
            }
        });
        let _ = tx.send(res);
    }) {
        with_share(&root, |s| {
            if s.in_flight == Some(generation) {
                s.in_flight = None;
                s.hung = false;
                WAIT.notify_all();
            }
        });
        return Err(io::Error::other(err));
    }
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(res) => res,
        Err(_) => {
            with_share(&root, |s| {
                if s.in_flight == Some(generation) {
                    s.hung = true;
                    WAIT.notify_all();
                }
            });
            Err(not_responding(root))
        }
    }
}

/// Forgets that a share hung (after it was mounted again): the next check asks afresh.
pub fn forget(root: &Path) {
    with_share(root, |s| {
        s.in_flight = None;
        s.hung = false;
        s.free = None;
        WAIT.notify_all();
    });
}

/// Free space on the share holding `dir`, without ever blocking: the last value read (at
/// most a minute old), while a fresh one is read in the background.
pub fn free_space_cached(dir: &Path, read: fn(&Path) -> Option<u64>) -> Option<u64> {
    let root = share_root(dir)?;
    let (cached, start) = with_share(&root, |s| {
        let fresh = s.free.is_some_and(|(_, t)| t.elapsed() < Duration::from_secs(60));
        let start = !fresh && !s.free_pending && !s.hung;
        if start {
            s.free_pending = true;
        }
        (s.free.map(|(v, _)| v), start)
    });
    if start {
        let dir = dir.to_path_buf();
        let _ = std::thread::Builder::new().name("fb-share-free".into()).spawn(move || {
            let v = read(&dir);
            with_share(&root, |s| {
                s.free_pending = false;
                s.free = v.map(|v| (v, Instant::now()));
            });
        });
    }
    cached
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn on_share(rest: &str) -> PathBuf {
        fuse_root().join("smb-share:server=192.168.1.198,share=gamingcrypt-drive").join(rest)
    }

    #[test]
    #[cfg(windows)] // UNC roots are the Windows view of the same model
    fn unc_share_paths_and_names() {
        let p = Path::new(r"\\nas\Music\2026\album");
        assert!(is_gvfs_path(&p));
        assert_eq!(share_root(p), Some(PathBuf::from(r"\\nas\Music")));
        assert_eq!(share_name(&PathBuf::from(r"\\nas\Music")), "Music on nas");
        assert!(!is_gvfs_path(Path::new(r"C:\work")));
        assert!(!is_gvfs_path(Path::new(r"\\nas"))); // the server itself is not a share
        assert_eq!(share_root(Path::new(r"C:\work")), None);
        assert!(check(Path::new(r"C:\work"), Duration::from_millis(1)).is_ok());
    }

    #[test]
    #[cfg(windows)] // the fixture hangs the fake probe, never the network
    fn a_dead_unc_times_out_and_later_checks_fail_fast() {
        let p = Path::new(r"\\fb-probe.test\nothere\x");
        let (release, wait) = mpsc::channel::<()>();
        let e = check_with(&p, Duration::from_millis(100), move |_| {
            let _ = wait.recv();
            Ok(())
        })
        .unwrap_err();
        assert_eq!(not_responding_share(&e), share_root(&p));
        assert_eq!(e.to_string(), "“nothere on fb-probe.test” is not responding.");
        let t = Instant::now();
        assert!(check_with(&p, Duration::from_secs(5), |_| Ok(())).is_err());
        assert!(t.elapsed() < Duration::from_secs(1));
        forget(&share_root(&p).unwrap());
        assert!(check_with(&p, Duration::from_secs(5), |_| Ok(())).is_ok());
        release.send(()).unwrap();
    }

    #[test]
    #[cfg(unix)] // the fixtures speak the fuse folder naming of GVfs
    fn share_paths_and_names() {
        let p = on_share("Windows Games/GTA4");
        assert!(is_gvfs_path(&p));
        let root = share_root(&p).unwrap();
        assert_eq!(root, on_share(""));
        assert_eq!(share_name(&root), "gamingcrypt-drive on 192.168.1.198");
        assert_eq!(share_name(&fuse_root().join("sftp:host=pi.local,user=me")), "me@pi.local");
        assert_eq!(share_name(&fuse_root().join("sftp:host=neon_whisper")), "neon_whisper");
        assert_eq!(share_root(Path::new("/home/me")), None);
        assert!(check(Path::new("/definitely/not/a/share"), Duration::from_millis(1)).is_ok());
    }

    #[test]
    #[cfg(unix)] // builds its fixture under the fuse root
    fn a_hanging_share_times_out_and_later_checks_fail_fast() {
        let p = on_share("hang-test");
        let (release, wait) = mpsc::channel::<()>();
        let e = check_with(&p, Duration::from_millis(100), move |_| {
            let _ = wait.recv();
            Ok(())
        })
        .unwrap_err();
        assert_eq!(not_responding_share(&e), share_root(&p));
        assert_eq!(e.to_string(), "“gamingcrypt-drive on 192.168.1.198” is not responding.");
        // The first probe is still stuck: no second thread, an answer at once.
        let t = Instant::now();
        assert!(check_with(&p, Duration::from_secs(5), |_| Ok(())).is_err());
        assert!(t.elapsed() < Duration::from_secs(1));
        // After a reconnect the share is asked again.
        forget(&share_root(&p).unwrap());
        assert!(check_with(&p, Duration::from_secs(5), |_| Ok(())).is_ok());
        release.send(()).unwrap();
        // Errors of the file system come through as they are.
        let e = check_with(&p, Duration::from_secs(5), |_| Err(io::Error::from(io::ErrorKind::NotFound))).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    #[cfg(unix)] // exercises the concurrent share probe path without touching a real mount
    fn concurrent_checks_on_a_healthy_share_wait_instead_of_timing_out() {
        let p1 = fuse_root().join("sftp:host=concurrent-healthy").join("a");
        let p2 = fuse_root().join("sftp:host=concurrent-healthy").join("b");
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        let p1_clone = p1.clone();
        let t1 = std::thread::spawn(move || {
            check_with(&p1_clone, Duration::from_secs(5), move |_| {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Ok(())
            })
        });
        started_rx.recv().unwrap();

        let p2_clone = p2.clone();
        let t2 = std::thread::spawn(move || check_with(&p2_clone, Duration::from_secs(5), |_| Ok(())));
        // Give t2 time to enter check_with while t1's probe is still in flight.
        std::thread::sleep(Duration::from_millis(30));
        release_tx.send(()).unwrap();

        assert!(t1.join().unwrap().is_ok());
        assert!(t2.join().unwrap().is_ok(), "a concurrent probe on a healthy share must wait, not fail with NotResponding");

        // A shorter-timeout waiter giving up behind a slower healthy probe must not poison the share.
        let p3 = fuse_root().join("sftp:host=concurrent-short-wait").join("a");
        let p4 = fuse_root().join("sftp:host=concurrent-short-wait").join("b");
        let (s2_tx, s2_rx) = mpsc::channel::<()>();
        let (r2_tx, r2_rx) = mpsc::channel::<()>();
        let p3_clone = p3.clone();
        let t3 = std::thread::spawn(move || {
            check_with(&p3_clone, Duration::from_secs(5), move |_| {
                let _ = s2_tx.send(());
                let _ = r2_rx.recv();
                Ok(())
            })
        });
        s2_rx.recv().unwrap();
        let e = check_with(&p4, Duration::from_millis(40), |_| Ok(())).unwrap_err();
        assert_eq!(not_responding_share(&e), share_root(&p4));
        r2_tx.send(()).unwrap();
        assert!(t3.join().unwrap().is_ok());
        assert!(check_with(&p4, Duration::from_secs(5), |_| Ok(())).is_ok());
    }
}

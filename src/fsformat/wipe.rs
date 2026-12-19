//! Overwriting a whole volume before it is formatted (README: *Overwriting a volume first*): every byte of
//! the device is written once, with zeros or with random bytes from the kernel's random source, so nothing
//! that was on it can be read back afterwards by anyone reading the device itself. The privileged run does
//! it after it unmounted the device and before the format tool writes the new file system.
//!
//! The run reports how far it is in a small file beside its answer file, and stops when the window puts a
//! stop file there: a volume whose overwrite was stopped is not formatted.

#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// What the volume is overwritten with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wipe {
    Zeros,
    Random,
}

impl Wipe {
    /// The word the choice travels as on the privileged run's command line.
    pub fn word(self) -> &'static str {
        match self {
            Wipe::Zeros => "zeros",
            Wipe::Random => "random",
        }
    }

    pub fn parse(word: &str) -> Option<Wipe> {
        match word {
            "zeros" => Some(Wipe::Zeros),
            "random" => Some(Wipe::Random),
            _ => None,
        }
    }

    /// What is written, as a sentence names it.
    pub fn bytes(self) -> &'static str {
        match self {
            Wipe::Zeros => "zeros",
            Wipe::Random => "random bytes",
        }
    }
}

/// One write: big enough that the device is written in long runs, small enough that a stop answers at once.
#[cfg(unix)]
const CHUNK: usize = 4 << 20;

/// How much is written before the device is asked to have it all: the progress then names what the device
/// holds, not what waits in memory, and a stop does not have gigabytes still to write.
#[cfg(unix)]
const FLUSH_EVERY: u64 = 64 << 20;

/// The file the run reports its progress in, beside the answer file.
pub fn progress_path(outcome: &Path) -> PathBuf {
    with_suffix(outcome, ".progress")
}

/// The file whose presence stops the run, beside the answer file.
pub fn stop_path(outcome: &Path) -> PathBuf {
    with_suffix(outcome, ".stop")
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// The progress as written: bytes done and bytes in all, each a number of fixed width, so that the file is
/// rewritten in place and a reader never meets half a number.
#[cfg(unix)]
fn progress_text(done: u64, total: u64) -> String {
    format!("{done:020} {total:020}\n")
}

/// The progress a run reported, if it reported any yet.
pub fn read_progress(path: &Path) -> Option<(u64, u64)> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut words = text.split_whitespace();
    let done = words.next()?.parse().ok()?;
    let total = words.next()?.parse().ok()?;
    Some((done, total))
}

/// How long the progress window measures the speed over: long enough to even out the pauses while the device
/// takes what was written, short enough that a card slowing down once its own cache is full shows at once.
pub const PACE_WINDOW: std::time::Duration = std::time::Duration::from_secs(30);

/// The words under the progress bar: the speed the recent reports show (`moved` bytes in `seconds`) and the
/// time the `left` bytes take at it. Without a measured speed yet it says it is measuring.
pub fn pace_words(moved: u64, seconds: f64, left: u64) -> String {
    if moved == 0 || seconds < 1.0 {
        return "Measuring the speed…".into();
    }
    let speed = moved as f64 / seconds;
    let rest = (left as f64 / speed).ceil() as u64;
    let time = match rest {
        0..=59 => "less than a minute left".to_string(),
        60..=5399 => format!("about {} minutes left", rest.div_ceil(60)),
        _ => {
            let minutes = rest.div_ceil(60);
            format!("about {} h {} min left", minutes / 60, minutes % 60)
        }
    };
    format!("{}/s · {time}", crate::fs::format::human_size(speed as u64))
}

/// Overwrites every byte of `device` with `with`. `progress` is a file already made for the report (the
/// privileged run makes it as it makes its answer file), and the run stops before its next write once
/// `stop` stands. The device is opened exclusively: a device something still holds open or mounted is refused
/// by the kernel itself, and nothing is written.
#[cfg(unix)]
pub fn overwrite(device: &Path, with: Wipe, mut progress: Option<File>, stop: Option<&Path>) -> Result<u64, String> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_EXCL);
    }
    let mut target = options.open(device).map_err(|e| format!("{} could not be opened to be overwritten: {e}", device.display()))?;
    let total = target.seek(SeekFrom::End(0)).map_err(|e| format!("the size of {} could not be read: {e}", device.display()))?;
    target.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut report = |done: u64, total: u64| {
        if let Some(file) = progress.as_mut() {
            let _ = file.seek(SeekFrom::Start(0)).and_then(|_| file.write_all(progress_text(done, total).as_bytes()));
        }
    };
    report(0, total);
    let mut buffer = vec![0u8; CHUNK];
    let (mut done, mut unflushed) = (0u64, 0u64);
    while done < total {
        if stop.is_some_and(|stop| std::fs::symlink_metadata(stop).is_ok()) {
            let _ = target.sync_data();
            return Err(format!("The overwrite was stopped after {} of {}; the volume was not formatted.", crate::fs::format::human_size(done), crate::fs::format::human_size(total)));
        }
        let size = (total - done).min(CHUNK as u64) as usize;
        if with == Wipe::Random {
            fill_random(&mut buffer[..size])?;
        }
        let (written, ended) = write_until_end(&mut target, &buffer[..size]).map_err(|e| format!("writing {} failed after {}: {e}", device.display(), crate::fs::format::human_size(done)))?;
        done += written as u64;
        if ended {
            // The device ended before the size it reported: every byte it has is written, which is the whole
            // overwrite, so the run goes on as if it had reached the end it named.
            if done == 0 {
                return Err(format!("{} took nothing: it reports itself full.", device.display()));
            }
            target.sync_data().map_err(|e| format!("{} did not take what was written: {e}", device.display()))?;
            report(done, done);
            return Ok(done);
        }
        unflushed += size as u64;
        if unflushed >= FLUSH_EVERY || done == total {
            target.sync_data().map_err(|e| format!("{} did not take what was written: {e}", device.display()))?;
            unflushed = 0;
            report(done, total);
        }
    }
    Ok(total)
}

/// Writes all of `bytes` unless the device ends first: how much it wrote and whether it reached the end. A
/// block device answers a write at or past its end with "no space left" (some kernels and card readers with
/// "file too large"); everything before that is written, so it is the end of the device and not a failure.
#[cfg(unix)]
fn write_until_end(target: &mut impl Write, mut bytes: &[u8]) -> std::io::Result<(usize, bool)> {
    let mut written = 0;
    while !bytes.is_empty() {
        match target.write(bytes) {
            Ok(0) => return Ok((written, true)),
            Ok(n) => {
                written += n;
                bytes = &bytes[n..];
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if is_device_end(&e) => return Ok((written, true)),
            Err(e) => return Err(e),
        }
    }
    Ok((written, false))
}

#[cfg(unix)]
fn is_device_end(e: &std::io::Error) -> bool {
    #[cfg(unix)]
    if matches!(e.raw_os_error(), Some(libc::ENOSPC) | Some(libc::EFBIG)) {
        return true;
    }
    matches!(e.kind(), std::io::ErrorKind::StorageFull | std::io::ErrorKind::FileTooLarge)
}

#[cfg(unix)]
/// Random bytes from the kernel's random source — what `/dev/random` reads, which on a current kernel never
/// blocks once the machine has started.
fn fill_random(buffer: &mut [u8]) -> Result<(), String> {
    let mut at = 0;
    while at < buffer.len() {
        let got = unsafe { libc::getrandom(buffer[at..].as_mut_ptr().cast(), buffer.len() - at, 0) };
        if got < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted { continue; }
            return Err(format!("the kernel's random source did not answer: {e}"));
        }
        at += got as usize;
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A device that takes `room` bytes and then answers as a block device past its end does.
    struct Ends { room: usize, took: Vec<u8>, error: i32 }
    impl Write for Ends {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let n = bytes.len().min(self.room - self.took.len());
            if n == 0 { return Err(std::io::Error::from_raw_os_error(self.error)); }
            self.took.extend_from_slice(&bytes[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }

    #[test]
    fn a_device_that_ends_before_its_size_is_written_to_its_end_and_not_failed() {
        for error in [libc::ENOSPC, libc::EFBIG] {
            let mut device = Ends { room: 1000, took: Vec::new(), error };
            assert_eq!(write_until_end(&mut device, &[7u8; 600]).unwrap(), (600, false));
            assert_eq!(write_until_end(&mut device, &[7u8; 600]).unwrap(), (400, true));
            assert_eq!(write_until_end(&mut device, &[7u8; 600]).unwrap(), (0, true));
            assert_eq!(device.took, vec![7u8; 1000]);
        }
        // Any other error is still a failure.
        let mut broken = Ends { room: 0, took: Vec::new(), error: libc::EIO };
        assert!(write_until_end(&mut broken, &[1]).is_err());
    }

    #[test]
    fn the_pace_names_the_speed_and_the_time_left_at_it() {
        assert_eq!(pace_words(0, 0.0, 8_000_000_000), "Measuring the speed…");
        assert_eq!(pace_words(64_000_000, 0.5, 8_000_000_000), "Measuring the speed…");
        // 20 MB/s: 3 GB take 150 s, 9 GB 450 s, 120 GB 6000 s.
        assert_eq!(pace_words(200_000_000, 10.0, 600_000_000), "20.0 MB/s · less than a minute left");
        assert_eq!(pace_words(200_000_000, 10.0, 9_000_000_000), "20.0 MB/s · about 8 minutes left");
        assert_eq!(pace_words(200_000_000, 10.0, 120_000_000_000), "20.0 MB/s · about 1 h 40 min left");
    }

    fn device(len: usize) -> (tempfile::TempDir, PathBuf) {
        let here = tempfile::tempdir().unwrap();
        let path = here.path().join("device");
        std::fs::write(&path, vec![0xA5u8; len]).unwrap();
        (here, path)
    }

    #[test]
    fn zeros_cover_every_byte_and_the_size_stays() {
        let len = CHUNK * 2 + 12345;
        let (here, path) = device(len);
        let progress = File::create(here.path().join("p")).unwrap();
        assert_eq!(overwrite(&path, Wipe::Zeros, Some(progress), None), Ok(len as u64));
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), len);
        assert!(bytes.iter().all(|b| *b == 0));
        assert_eq!(read_progress(&here.path().join("p")), Some((len as u64, len as u64)));
    }

    #[test]
    fn random_bytes_leave_nothing_of_what_was_there() {
        let len = CHUNK + 999;
        let (_here, path) = device(len);
        overwrite(&path, Wipe::Random, None, None).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), len);
        // Of random bytes about one in 256 matches the old pattern, and no long run of zeros appears.
        let old = bytes.iter().filter(|b| **b == 0xA5).count();
        assert!(old < len / 100, "{old} bytes still read as before");
        assert!(bytes.windows(64).all(|w| w.iter().any(|b| *b != 0)));
    }

    #[test]
    fn a_stop_file_stops_before_anything_is_written() {
        let (here, path) = device(CHUNK + 1);
        let stop = here.path().join("stop");
        std::fs::write(&stop, "").unwrap();
        let why = overwrite(&path, Wipe::Zeros, None, Some(&stop)).unwrap_err();
        assert!(why.contains("stopped") && why.contains("not formatted"), "{why}");
        assert!(std::fs::read(&path).unwrap().iter().all(|b| *b == 0xA5));
    }

    #[test]
    fn a_missing_device_is_refused_in_words() {
        let why = overwrite(Path::new("/dev/failbrauwser-no-such-device"), Wipe::Zeros, None, None).unwrap_err();
        assert!(why.contains("could not be opened"), "{why}");
    }

    #[test]
    fn the_progress_and_stop_files_lie_beside_the_answer() {
        let outcome = Path::new("/run/user/1000/failbrauwser/failbrauwser---format-7.out");
        assert_eq!(progress_path(outcome), Path::new("/run/user/1000/failbrauwser/failbrauwser---format-7.out.progress"));
        assert_eq!(stop_path(outcome), Path::new("/run/user/1000/failbrauwser/failbrauwser---format-7.out.stop"));
        assert_eq!(Wipe::parse(Wipe::Random.word()), Some(Wipe::Random));
        assert_eq!(Wipe::parse("ones"), None);
    }
}

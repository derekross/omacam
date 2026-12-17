//! Continuous light for one rear photo on Komodo.
//!
//! A helper process (this binary, re-run with `HELPER`) turns the torch on
//! at its full torch level (`max_brightness`: torch mode, which the LED
//! driver already limits to a current it can hold continuously) and off
//! again, so the light goes off even if the preview stalls or the app
//! exits. Once the light is on it says "ready" on stdout, then keeps the
//! light on until its stdin, a pipe from the app, reads a byte or reaches
//! the end, or [`HOLD_CAP`] passes, whichever comes first. The app keeps
//! the pipe ([`Hold`]) until the still is captured or the capture ends any
//! other way, so a full-resolution still, which stops and restarts the
//! stream, is lit as well as a quick one; an app that dies closes the pipe
//! too. The helper ignores the signals a logout or a terminal sends, so it
//! always gets to switch the light off itself.
//!
//! The torch has no hardware timer, and a killed helper can't clean up
//! after itself. The helper holds an exclusive lock on a lock file in the
//! runtime directory for as long as it may have the light on, and records
//! in that file, while holding the lock, "on <level>" before it lights and
//! nothing once the light is off. The lock file is never removed, and the
//! kernel drops the lock when the helper dies however it dies. So whoever
//! gets the lock knows no helper is running, and the state it reads was
//! written in full. When a helper exits, and at startup, the app tries the
//! lock without waiting: held means a helper (perhaps another omacam
//! window's) is lighting, so leave it; free with "on <level>" recorded
//! means a helper died with the light on: turn it off if it is still at
//! that level and record nothing, both before letting go of the lock. A
//! torch someone turned on from Quick Settings at another level, or after
//! a helper switched off, is left alone. Quick Settings turns the torch on
//! at 100%, which is the helper's level too: such a torch is turned off
//! only if a helper was killed with the light on and the torch was turned
//! on from Quick Settings before the next cleanup (the helper's exit seen
//! by the app, the next helper, or the next omacam start).
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

pub const HELPER: &str = "--komodo-fill-once";
/// The longest the helper keeps the light on when the app doesn't let go
/// first: longer than a Full still can take (0.5 s focus wait plus
/// the 6 s still timeout).
const HOLD_CAP: Duration = Duration::from_secs(8);
// Relative to the sysfs root, "/" on the phone.
const LED: &str = "sys/class/leds/white:torch";
const BOARD: &str = "sys/firmware/devicetree/base/compatible";
const DRIVER: &str = "sys/bus/i2c/drivers/lm3644";

fn brightness(root: &Path) -> PathBuf {
    root.join(LED).join("brightness")
}

/// The level the helper lights at: the torch's full level.
fn max_level(root: &Path) -> io::Result<u32> {
    fs::read_to_string(root.join(LED).join("max_brightness"))?
        .trim()
        .parse()
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| io::Error::other("unknown torch maximum"))
}

/// The file whose lock a helper holds while it may have the light on.
fn lock_path() -> PathBuf {
    gtk4::glib::user_runtime_dir().join("omacam/fill-light.lock")
}

fn matches_board(path: &Path) -> bool {
    fs::read(path).is_ok_and(|v| v.split(|&b| b == 0).any(|x| x == b"google,zumapro-komodo"))
}

/// Komodo's LM3644 torch, and this process may switch it. Omamobile grants
/// the desktop user write access with a udev rule; without one, offering
/// the light would only cancel photos.
fn available_in(root: &Path) -> bool {
    matches_board(&root.join(BOARD))
        && fs::canonicalize(root.join(LED).join("device/driver"))
            .is_ok_and(|p| fs::canonicalize(root.join(DRIVER)).is_ok_and(|d| p == d))
        // Opening a sysfs attribute changes nothing until it is written.
        && OpenOptions::new()
            .read(true)
            .write(true)
            .open(brightness(root))
            .is_ok()
}

pub fn available() -> bool {
    available_in(Path::new("/"))
}

fn level(f: &File) -> io::Result<u32> {
    let mut b = [0; 24];
    let n = f.read_at(&mut b, 0)?;
    std::str::from_utf8(&b[..n])
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .ok_or_else(|| io::Error::other("unknown torch level"))
}

fn set(f: &File, value: &[u8]) -> io::Result<()> {
    if f.write_at(value, 0)? != value.len() {
        return Err(io::Error::other("short brightness write"));
    }
    Ok(())
}

/// Turn the light off if it is still at the helper's level `on`: a torch
/// set to another level from Quick Settings since stays. One that can't be
/// read is turned off.
fn off(f: &File, on: u32) -> io::Result<()> {
    if !matches!(level(f), Ok(n) if n != on) {
        set(f, b"0\n")?;
    }
    Ok(())
}

/// Take `f`'s exclusive lock without waiting. Ok(false): someone else
/// holds it. The lock goes with the open file, so the kernel releases it
/// when the holder closes the file or dies.
fn try_lock(f: &File) -> io::Result<bool> {
    // SAFETY: flock only takes a file descriptor, which `f` keeps open.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    if e.kind() == io::ErrorKind::WouldBlock {
        Ok(false)
    } else {
        Err(e)
    }
}

/// Record the level a helper may have the light on at, or None once it is
/// off. Only the holder of the lock writes or reads this, so no reader sees
/// half a write.
fn record(lock: &File, on: Option<u32>) -> io::Result<()> {
    lock.set_len(0)?;
    if let Some(n) = on {
        lock.write_all_at(format!("on {n}\n").as_bytes(), 0)?;
    }
    Ok(())
}

fn recorded(lock: &File) -> io::Result<Option<u32>> {
    let mut b = [0; 24];
    let n = lock.read_at(&mut b, 0)?;
    Ok(std::str::from_utf8(&b[..n])
        .ok()
        .and_then(|s| s.trim().strip_prefix("on "))
        .and_then(|s| s.parse().ok()))
}

/// With the lock held: if a helper died with the light on, turn it off
/// (unless it is at another level now) and record that. Returns whether a
/// light was turned off.
fn clear_locked(lock: &File, path: &Path) -> io::Result<bool> {
    let Some(on) = recorded(lock)? else {
        return Ok(false);
    };
    let f = OpenOptions::new().read(true).write(true).open(path)?;
    let was_on = matches!(level(&f), Ok(n) if n == on);
    off(&f, on)?;
    record(lock, None)?;
    Ok(was_on)
}

struct Light<'a> {
    file: &'a File,
    lock: &'a File,
    on: u32,
    armed: bool,
}

impl Light<'_> {
    fn stop(&mut self) -> io::Result<()> {
        if self.armed {
            off(self.file, self.on)?;
            self.armed = false;
            // Left "on" if the light couldn't be turned off, for the
            // cleanup.
            let _ = record(self.lock, None);
        }
        Ok(())
    }
}

impl Drop for Light<'_> {
    fn drop(&mut self) {
        // Also covers a failed initial write, unwinding and one retry
        // if the explicit off request failed.
        let _ = self.stop();
    }
}

fn open_lock(lock_path: &Path) -> io::Result<File> {
    if let Some(dir) = lock_path.parent() {
        fs::create_dir_all(dir)?;
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path)
}

/// Take the lock for a helper. Another helper holds it for as long as its
/// photo takes, a cleanup only for a moment: wait out the latter only.
fn lock_for_helper(lock: &File) -> io::Result<()> {
    for _ in 0..20 {
        if try_lock(lock)? {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Err(io::Error::other("light in use"))
}

/// Light the torch at level `on` for as long as `hold` runs.
fn pulse(
    path: &Path,
    lock_path: &Path,
    on: u32,
    hold: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let f = OpenOptions::new().read(true).write(true).open(path)?;
    // No light without the record that lets the app turn it off. Declared
    // before `light`, so the lock outlives it.
    let lock = open_lock(lock_path)?;
    lock_for_helper(&lock)?;
    clear_locked(&lock, path)?;
    if level(&f)? != 0 {
        return Err(io::Error::other("torch already in use"));
    }
    record(&lock, Some(on))?;
    let mut light = Light {
        file: &f,
        lock: &lock,
        on,
        armed: true,
    };
    set(&f, format!("{on}\n").as_bytes())?;
    if level(&f)? != on {
        return Err(io::Error::other("torch unavailable"));
    }
    let result = hold();
    light.stop()?;
    result
}

/// Wait until `release` has a byte to read or is at its end (the app is
/// done with the light, or gone), or `cap` passes. Returns whether the app
/// let go before the cap.
fn wait_for_release(release: impl AsFd, cap: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + cap;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(false);
        }
        let mut fd = libc::pollfd {
            fd: release.as_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = i32::try_from(left.as_millis()).unwrap_or(i32::MAX).max(1);
        // SAFETY: poll reads and writes the one pollfd, which lives across
        // the call; `release` keeps the descriptor open.
        let n = unsafe { libc::poll(&mut fd, 1, ms) };
        if n > 0 {
            // Readable, hung up or an error: the light goes off either way.
            return Ok(true);
        }
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}

/// The helper on the sysfs tree at `root`: light at the torch's full level,
/// say "ready" on `ready`, and switch off when `release` lets go or `cap`
/// passes.
fn helper(
    root: &Path,
    lock_path: &Path,
    release: impl AsFd,
    mut ready: impl Write,
    cap: Duration,
) -> io::Result<()> {
    let on = max_level(root)?;
    pulse(&brightness(root), lock_path, on, || {
        writeln!(ready, "ready")?;
        ready.flush()?;
        wait_for_release(release, cap)?;
        Ok(())
    })
}

/// Turn off a light a helper left on: only if no helper holds the lock and
/// one recorded the light on. Returns whether a light was turned off.
fn clear_stale_in(path: &Path, lock_path: &Path) -> io::Result<bool> {
    // No lock file: no helper has run since boot.
    let lock = match OpenOptions::new().read(true).write(true).open(lock_path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if !try_lock(&lock)? {
        return Ok(false);
    }
    clear_locked(&lock, path)
}

/// Turn off a light a killed helper left on (see the module comment).
pub fn clear_stale() {
    match clear_stale_in(&brightness(Path::new("/")), &lock_path()) {
        Ok(true) => tracing::warn!("turned off a fill light left on"),
        Ok(false) => {}
        Err(e) => tracing::warn!("couldn't clear a stale fill light: {e}"),
    }
}

/// Let the helper switch the light off itself when the session ends or a
/// terminal's Ctrl+C reaches the app's process group.
fn ignore_stop_signals() {
    for sig in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
        // SAFETY: SIG_IGN installs no handler code; called before the
        // helper starts any thread.
        unsafe {
            libc::signal(sig, libc::SIG_IGN);
        }
    }
}

pub fn run_helper() -> io::Result<()> {
    ignore_stop_signals();
    let root = Path::new("/");
    if !available_in(root) {
        return Err(io::Error::other("expected Komodo LM3644"));
    }
    helper(root, &lock_path(), io::stdin(), io::stdout(), HOLD_CAP)
}

/// The light is on while this lives: dropping it closes the helper's stdin,
/// and the helper switches the light off.
pub struct Hold {
    _release: ChildStdin,
}

/// Start a helper and wait for its light. Some while the light is on at
/// the full torch level; keep the [`Hold`] until the photo is taken.
pub async fn start() -> Option<Hold> {
    let (tx, rx) = async_channel::bounded(1);
    let job =
        std::thread::Builder::new()
            .name("fill-light".into())
            .spawn(move || -> io::Result<()> {
                // This process's own binary, even when a package upgrade
                // has replaced the file since the app started (then
                // current_exe() names a deleted path).
                let mut child = Command::new("/proc/self/exe")
                    .arg(HELPER)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()?;
                let release = child.stdin.take();
                if let (Some(pipe), Some(release)) = (child.stdout.take(), release) {
                    let mut line = String::new();
                    if io::BufReader::new(pipe).read_line(&mut line).is_ok() && line == "ready\n" {
                        // Refused (the app gave up waiting) or not, the
                        // pipe is dropped with the channel once `tx` goes.
                        let _ = tx.send_blocking((Instant::now(), Hold { _release: release }));
                    }
                }
                // No pipe left here: the helper doesn't wait on this thread.
                drop(tx);
                if !child.wait()?.success() {
                    tracing::warn!("Komodo fill light failed");
                }
                // A helper that was killed leaves the light on.
                clear_stale();
                Ok(())
            });
    if job.is_err() {
        return None;
    }
    let timeout = Duration::from_millis(800);
    let Ok(Ok((on, hold))) = gtk4::glib::future_with_timeout(timeout, rx.recv()).await else {
        return None;
    };
    gtk4::glib::timeout_future(Duration::from_millis(200)).await;
    let root = Path::new("/");
    let lit = on.elapsed() < timeout
        && max_level(root).is_ok_and(|max| {
            File::open(brightness(root))
                .and_then(|f| level(&f))
                .is_ok_and(|n| n == max)
        });
    lit.then_some(hold)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixStream;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("omacam-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The torch level in a test file. The helper writes at the start
    /// without truncating, as sysfs takes it, so "0\n" over "53\n" leaves
    /// a line break more.
    fn lit(p: &Path) -> io::Result<String> {
        Ok(fs::read_to_string(p)?.trim().to_owned())
    }

    /// Whether another open file can take the lock right now.
    fn lock_free(lock: &Path) -> bool {
        try_lock(&File::open(lock).unwrap()).unwrap()
    }

    #[test]
    fn pulse_checks_board_and_cleans_up_after_errors() {
        let dir = scratch("fill");
        let p = dir.join("brightness");
        let m = dir.join("run/omacam/fill-light.lock");
        let mut tmp = File::create_new(&p).unwrap();
        tmp.write_all(b"google,zumapro-komodo-test\0").unwrap();
        assert!(!matches_board(&p));
        fs::write(&p, b"google,zumapro-komodo\0google,zumapro\0").unwrap();
        assert!(matches_board(&p));
        fs::write(&p, b"0\n").unwrap();
        pulse(&p, &m, 53, || {
            assert_eq!(lit(&p)?, "53");
            // Recorded on at its level, and locked, while the light is on.
            assert_eq!(fs::read(&m)?, b"on 53\n");
            assert!(!lock_free(&m));
            Ok(())
        })
        .unwrap();
        assert_eq!(lit(&p).unwrap(), "0");
        // The lock file stays, recorded off and unlocked.
        assert_eq!(fs::read(&m).unwrap(), b"");
        assert!(lock_free(&m));
        assert!(pulse(&p, &m, 53, || Err(io::Error::other("reader closed"))).is_err());
        assert_eq!(lit(&p).unwrap(), "0");
        assert_eq!(fs::read(&m).unwrap(), b"");
        let unwound = std::panic::catch_unwind(|| {
            let _ = pulse(&p, &m, 53, || panic!("simulate an interrupted photo"));
        });
        assert!(unwound.is_err());
        assert_eq!(lit(&p).unwrap(), "0");
        assert_eq!(fs::read(&m).unwrap(), b"");
        assert!(lock_free(&m));
        // Set to another level from Quick Settings while lit: it stays.
        pulse(&p, &m, 53, || fs::write(&p, b"20\n")).unwrap();
        assert_eq!(lit(&p).unwrap(), "20");
        assert_eq!(fs::read(&m).unwrap(), b"");
        assert!(pulse(&p, &m, 53, || panic!("busy torch")).is_err());
        assert_eq!(lit(&p).unwrap(), "20");
        assert_eq!(fs::read(&m).unwrap(), b"");
        fs::write(&p, b"unknown").unwrap();
        assert!(pulse(&p, &m, 53, || panic!("unreadable level")).is_err());
        assert_eq!(lit(&p).unwrap(), "unknown");
        assert_eq!(fs::read(&m).unwrap(), b"");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_helper_refuses_while_another_holds_the_lock() {
        let dir = scratch("fill-busy");
        let p = dir.join("brightness");
        let m = dir.join("fill-light.lock");
        fs::write(&p, b"0\n").unwrap();
        // Another window's helper, between taking the lock and lighting.
        let other = open_lock(&m).unwrap();
        assert!(try_lock(&other).unwrap());
        record(&other, Some(53)).unwrap();
        let e = pulse(&p, &m, 53, || {
            panic!("lit while another helper had the lock")
        });
        assert_eq!(e.unwrap_err().to_string(), "light in use");
        assert_eq!(lit(&p).unwrap(), "0");
        assert_eq!(fs::read(&m).unwrap(), b"on 53\n");
        // Once it is gone the next helper lights.
        record(&other, None).unwrap();
        drop(other);
        pulse(&p, &m, 53, || Ok(())).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    /// A Komodo sysfs tree under `root` with the torch off.
    fn komodo(root: &Path, max: &[u8]) {
        use std::os::unix::fs::symlink;
        let led = root.join(LED);
        fs::create_dir_all(led.join("device")).unwrap();
        fs::create_dir_all(root.join(DRIVER)).unwrap();
        fs::create_dir_all(root.join(BOARD).parent().unwrap()).unwrap();
        fs::write(root.join(BOARD), b"google,zumapro-komodo\0google,zumapro\0").unwrap();
        fs::write(led.join("brightness"), b"0\n").unwrap();
        fs::write(led.join("max_brightness"), max).unwrap();
        symlink(root.join(DRIVER), led.join("device/driver")).unwrap();
    }

    #[test]
    fn available_needs_the_board_the_driver_and_write_access() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = scratch("fill-sysfs");
        let led = root.join(LED);
        fs::create_dir_all(&led).unwrap();
        fs::create_dir_all(root.join(DRIVER)).unwrap();
        fs::create_dir_all(root.join(BOARD).parent().unwrap()).unwrap();
        fs::write(root.join(BOARD), b"google,zumapro-komodo\0google,zumapro\0").unwrap();
        fs::write(led.join("brightness"), b"0\n").unwrap();
        assert!(!available_in(&root), "no driver link");
        fs::create_dir_all(root.join("sys/bus/i2c/drivers/other")).unwrap();
        fs::create_dir_all(led.join("device")).unwrap();
        symlink(
            root.join("sys/bus/i2c/drivers/other"),
            led.join("device/driver"),
        )
        .unwrap();
        assert!(!available_in(&root), "another driver");
        fs::remove_file(led.join("device/driver")).unwrap();
        symlink(root.join(DRIVER), led.join("device/driver")).unwrap();
        assert!(available_in(&root));
        // No udev rule: the attribute is root's and read-only to us. Root
        // writes anyway, so only check where the tests don't run as root.
        let b = led.join("brightness");
        fs::set_permissions(&b, fs::Permissions::from_mode(0o444)).unwrap();
        if OpenOptions::new().write(true).open(&b).is_err() {
            assert!(!available_in(&root), "read-only brightness");
        }
        fs::set_permissions(&b, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(root.join(BOARD), b"google,zumapro-tegu\0google,zumapro\0").unwrap();
        assert!(!available_in(&root), "another board");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_light_is_the_torch_maximum() {
        let root = scratch("fill-max");
        komodo(&root, b"53\n");
        assert!(available_in(&root));
        assert_eq!(max_level(&root).unwrap(), 53);
        for bad in [&b"0\n"[..], b"", b"full"] {
            fs::write(root.join(LED).join("max_brightness"), bad).unwrap();
            assert!(max_level(&root).is_err());
            let (_app, release) = UnixStream::pair().unwrap();
            let lock = root.join("fill-light.lock");
            assert!(helper(&root, &lock, release, io::sink(), HOLD_CAP).is_err());
            assert_eq!(lit(&brightness(&root)).unwrap(), "0");
        }
        fs::remove_dir_all(root).unwrap();
    }

    /// Run a helper on `root` in a thread, wait for its "ready", and return
    /// the app's end of its stdin and the thread.
    fn lit_helper(
        root: &Path,
        lock: &Path,
        cap: Duration,
    ) -> (UnixStream, std::thread::JoinHandle<io::Result<()>>) {
        let (app, release) = UnixStream::pair().unwrap();
        let (mut ready_rx, ready_tx) = UnixStream::pair().unwrap();
        let (root, lock) = (root.to_owned(), lock.to_owned());
        let job = std::thread::spawn(move || helper(&root, &lock, release, ready_tx, cap));
        let mut line = [0; 6];
        ready_rx.read_exact(&mut line).unwrap();
        assert_eq!(&line, b"ready\n");
        (app, job)
    }

    #[test]
    fn the_helper_holds_the_light_until_the_app_lets_go() {
        let root = scratch("fill-hold");
        komodo(&root, b"53\n");
        let b = brightness(&root);
        let lock = root.join("run/omacam/fill-light.lock");

        // The app closes the pipe (the photo is taken, or the app is gone).
        let started = Instant::now();
        let (app, job) = lit_helper(&root, &lock, Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(lit(&b).unwrap(), "53", "still on while held");
        assert_eq!(fs::read(&lock).unwrap(), b"on 53\n");
        assert!(!lock_free(&lock));
        drop(app);
        job.join().unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(lit(&b).unwrap(), "0");
        assert_eq!(fs::read(&lock).unwrap(), b"");
        assert!(lock_free(&lock));

        // The app writes a byte instead.
        let (mut app, job) = lit_helper(&root, &lock, Duration::from_secs(30));
        assert_eq!(lit(&b).unwrap(), "53");
        app.write_all(b"x").unwrap();
        job.join().unwrap().unwrap();
        assert_eq!(lit(&b).unwrap(), "0");
        assert_eq!(fs::read(&lock).unwrap(), b"");

        // The app never lets go: off at the cap.
        let started = Instant::now();
        let (app, job) = lit_helper(&root, &lock, Duration::from_millis(400));
        job.join().unwrap().unwrap();
        let held = started.elapsed();
        assert!(held >= Duration::from_millis(400), "{held:?}");
        assert!(held < Duration::from_secs(10), "{held:?}");
        assert_eq!(lit(&b).unwrap(), "0");
        assert_eq!(fs::read(&lock).unwrap(), b"");
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_light_left_on_by_a_killed_helper_is_cleared_once() {
        let dir = scratch("fill-stale");
        let p = dir.join("brightness");
        let m = dir.join("omacam/fill-light.lock");

        // No helper has run: a torch from Quick Settings stays on.
        fs::write(&p, b"53\n").unwrap();
        assert!(!clear_stale_in(&p, &m).unwrap());
        assert_eq!(lit(&p).unwrap(), "53");
        assert!(!m.exists());

        // Another window's helper holds the lock: leave its light and its
        // record alone.
        let helper = open_lock(&m).unwrap();
        assert!(try_lock(&helper).unwrap());
        record(&helper, Some(53)).unwrap();
        assert!(!clear_stale_in(&p, &m).unwrap());
        assert_eq!(lit(&p).unwrap(), "53");
        assert_eq!(fs::read(&m).unwrap(), b"on 53\n");

        // That helper is killed with the light at its level: turn it off,
        // once.
        drop(helper);
        assert!(clear_stale_in(&p, &m).unwrap());
        assert_eq!(lit(&p).unwrap(), "0");
        assert_eq!(fs::read(&m).unwrap(), b"");
        assert!(lock_free(&m));
        fs::write(&p, b"53\n").unwrap();
        assert!(
            !clear_stale_in(&p, &m).unwrap(),
            "recorded off: Quick Settings"
        );
        assert_eq!(lit(&p).unwrap(), "53");

        // Set to another level from Quick Settings since the helper died:
        // keep it, and record off.
        fs::write(&p, b"20\n").unwrap();
        fs::write(&m, b"on 53\n").unwrap();
        assert!(!clear_stale_in(&p, &m).unwrap());
        assert_eq!(lit(&p).unwrap(), "20");
        assert_eq!(fs::read(&m).unwrap(), b"");

        // A record without a level is no helper's: leave the torch.
        fs::write(&p, b"53\n").unwrap();
        fs::write(&m, b"on\n").unwrap();
        assert!(!clear_stale_in(&p, &m).unwrap());
        assert_eq!(lit(&p).unwrap(), "53");

        // The next helper clears a stale record itself, then lights.
        fs::write(&m, b"on 53\n").unwrap();
        pulse(&p, &m, 53, || {
            assert_eq!(lit(&p)?, "53");
            assert_eq!(fs::read(&m)?, b"on 53\n");
            Ok(())
        })
        .unwrap();
        assert_eq!(lit(&p).unwrap(), "0");
        assert_eq!(fs::read(&m).unwrap(), b"");
        fs::remove_dir_all(dir).unwrap();
    }
}

use std::ffi::{CString, OsStr, OsString};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::Parser;
use nix::poll::{poll, PollFd, PollFlags};
use nix::sys::signal::{SigSet, Signal};
use nix::sys::signalfd::{SfdFlags, SignalFd};
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;

use letsnote_wheelpad::config::Config;
use letsnote_wheelpad::detector::CircularDetector;
use letsnote_wheelpad::error::{Error, Result};
use letsnote_wheelpad::evdev::InputDevice;
use letsnote_wheelpad::fsm::{Action, Fsm, FsmState};
use letsnote_wheelpad::uinput::{UinputTouchpad, UinputWheel};

/// 5 second watchdog — if the FSM has been Scrolling without consuming a
/// packet for this long, force back to Idle so passthrough resumes and
/// the cursor unfreezes.
const SCROLLING_WATCHDOG: Duration = Duration::from_secs(5);

/// Bound raw-frame buffering when an outer-ring contact produces many
/// reports but too little meaningful motion for the intent classifier.
/// Normal moving gestures resolve much earlier (after 3–20 samples).
const MAX_PENDING_TOUCHPAD_FRAMES: usize = 64;

/// Time bound on `Moving` (pending intent) before falling back to pointer
/// passthrough. Prevents a stationary touch-and-hold in the outer ring from
/// sitting in `pending_touchpad_frames` indefinitely or being replayed as a
/// zero-duration tap on lift.
const PENDING_INTENT_TIMEOUT: Duration = Duration::from_millis(180);

#[derive(Parser, Debug)]
#[command(
    name = "letsnote-wheelpad",
    version,
    about = "Userland daemon: Panasonic Let's Note WheelPad circular touchpad scroll on Linux"
)]
struct Args {
    /// Path to config file. Defaults to $XDG_CONFIG_HOME/letsnote-wheelpad/config.toml.
    #[arg(long)]
    config: Option<PathBuf>,

    /// Override the evdev device path (e.g. /dev/input/event4). Bypasses
    /// the device_name_regex search.
    #[arg(long)]
    device: Option<PathBuf>,

    /// Increase logging verbosity to DEBUG.
    #[arg(long)]
    debug: bool,
}

fn main() {
    let args = Args::parse();
    if let Err(e) = run(args) {
        eprintln!("letsnote-wheelpad: {e}");
        std::process::exit(1);
    }
}

fn run(args: Args) -> Result<()> {
    let explicit_config = args.config.is_some();
    let config_path = args.config.unwrap_or_else(Config::default_path);
    let (mut config, config_loaded) = match Config::load_if_exists(&config_path)? {
        Some(cfg) => (cfg, true),
        None if explicit_config => {
            return Err(Error::ConfigIo {
                path: config_path,
                source: std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "specified config file does not exist",
                ),
            });
        }
        None => (Config::default(), false),
    };

    init_tracing(&config, args.debug);

    if config_loaded {
        info!(?config_path, "config loaded");
    } else {
        info!(?config_path, "config file not found; using defaults");
    }
    debug!(?config, "effective config");

    // 1. Open the physical touchpad.
    let device_path = match args.device.or_else(|| config.device.clone()) {
        Some(p) => p,
        None => InputDevice::find_by_name(&config.device_name_regex)?,
    };
    info!(path = %device_path.display(), "opening touchpad");
    let mut input = InputDevice::open(&device_path)?;
    info!(
        x_range = %format!("[{}, {}]", input.abs_x_min, input.abs_x_max),
        y_range = %format!("[{}, {}]", input.abs_y_min, input.abs_y_max),
        center = %format!("({}, {})", input.center_x, input.center_y),
        radius = input.radius,
        "touchpad ranges queried"
    );

    // 2. Construct the virtual touchpad BEFORE we grab the physical
    //    pad — it has to read the physical pad's capabilities, and we
    //    want any uinput-creation failure to happen before libinput
    //    loses access. If uinput device creation fails (e.g., missing
    //    kernel module) we exit cleanly without a grab held.
    let mut vtouchpad = UinputTouchpad::create_from_physical(&input.device)?;
    info!("virtual touchpad created");

    // 3. Construct the virtual wheel — same lifecycle considerations.
    let mut vwheel = UinputWheel::create()?;
    info!("virtual wheel created");

    // 4. Set up signalfd BEFORE grabbing the physical touchpad so SIGTERM /
    //    SIGINT are delivered race-free through poll() from the moment we
    //    take ownership of the device.
    let mut sigfd = setup_signalfd()?;

    // 5. Grab the physical pad permanently. After this point libinput
    //    sees no events from the physical device; everything flows
    //    through our virtual touchpad. Releasing the grab is handled
    //    by `Drop` on `input.device` (and by the panic-safety cleanup
    //    after the main loop returns).
    input
        .device
        .grab()
        .map_err(|source| Error::Grab { source })?;
    info!("physical touchpad grabbed (passthrough mode)");

    // 6. Notify systemd we're ready.
    if let Err(e) = sd_notify_ready() {
        warn!("sd_notify Ready failed (acceptable outside systemd): {e}");
    }

    // 7. Build the algorithm and FSM.
    let mut detector = CircularDetector::new();
    let mut fsm = Fsm::with_radius(input.center_x, input.center_y, input.radius);

    // 8. Main loop.
    let config_watcher = ConfigWatcher::new(&config_path);
    if config_watcher.is_some() {
        info!(?config_path, "watching config directory for live reload");
    }
    let raw_fd = input.device.as_raw_fd();
    let sig_raw_fd = sigfd.as_raw_fd();
    let watch_raw_fd = config_watcher.as_ref().map(|w| w.as_raw_fd());
    let mut last_packet_at = Instant::now();
    let mut pending_since: Option<Instant> = None;
    // Outer-ring single-finger frames are held here while the FSM decides
    // whether they are circular intent or ordinary pointer/multi-touch.
    // Each entry remains one SYN_REPORT-bounded physical frame.
    let mut pending_touchpad_frames: Vec<Vec<evdev::InputEvent>> = Vec::new();

    loop {
        // While scrolling, cap the wait so the watchdog can fire when
        // packet flow truly stalls; while in Moving, cap the wait so a
        // stationary outer-ring touch flushes to passthrough on timeout.
        let timeout_ms: i32 = if fsm.is_scrolling() {
            let remaining = SCROLLING_WATCHDOG.saturating_sub(last_packet_at.elapsed());
            remaining.as_millis().max(1).min(i32::MAX as u128) as i32
        } else if let Some(since) = pending_since {
            let remaining = PENDING_INTENT_TIMEOUT.saturating_sub(since.elapsed());
            remaining.as_millis().max(1).min(i32::MAX as u128) as i32
        } else {
            -1
        };
        // SAFETY: raw_fd, sig_raw_fd, and watch_raw_fd are owned by
        // `input.device`, `sigfd`, and `config_watcher`, all of which outlive
        // the borrows for this iteration.
        let borrowed_input = unsafe { BorrowedFd::borrow_raw(raw_fd) };
        let borrowed_sig = unsafe { BorrowedFd::borrow_raw(sig_raw_fd) };
        let borrowed_watch = watch_raw_fd.map(|fd| unsafe { BorrowedFd::borrow_raw(fd) });
        let mut fds = Vec::with_capacity(3);
        fds.push(PollFd::new(&borrowed_input, PollFlags::POLLIN));
        fds.push(PollFd::new(&borrowed_sig, PollFlags::POLLIN));
        if let Some(ref wfd) = borrowed_watch {
            fds.push(PollFd::new(wfd, PollFlags::POLLIN));
        }
        let n = match poll(&mut fds, timeout_ms) {
            Ok(n) => n,
            Err(nix::errno::Errno::EINTR) => continue,
            Err(e) => {
                error!("poll error: {e}");
                return Err(Error::Poll { source: e });
            }
        };

        if fds[1]
            .revents()
            .is_some_and(|flags| flags.contains(PollFlags::POLLIN))
        {
            let mut should_exit = false;
            while let Ok(Some(info)) = sigfd.read_signal() {
                if info.ssi_signo == Signal::SIGHUP as u32 {
                    reload_scroll_config(&mut config, &config_path, "SIGHUP");
                } else {
                    info!(signal = info.ssi_signo, "received termination signal");
                    should_exit = true;
                }
            }
            if should_exit {
                break;
            }
            continue;
        }

        if let (Some(watcher), Some(watch_pfd)) = (&config_watcher, fds.get(2)) {
            if watch_pfd
                .revents()
                .is_some_and(|flags| flags.contains(PollFlags::POLLIN))
            {
                if watcher.drain_config_changed() {
                    reload_scroll_config(&mut config, &config_path, "inotify");
                }
                if !fds[0]
                    .revents()
                    .is_some_and(|flags| flags.contains(PollFlags::POLLIN))
                {
                    continue;
                }
            }
        }

        if n == 0 {
            // Timeout. Handle either the Scrolling watchdog or the Moving
            // pending-intent timeout.
            if fsm.is_scrolling() && last_packet_at.elapsed() >= SCROLLING_WATCHDOG {
                if input.verify_active_contact() {
                    // A finger is genuinely still resting on the touchpad
                    // (e.g. pausing while reading); keep the scrolling
                    // session alive instead of leaking a mid-gesture lift.
                    last_packet_at = Instant::now();
                } else {
                    warn!("scrolling watchdog fired — forcing idle, resuming passthrough");
                    fsm.force_idle(&mut detector);
                    pending_touchpad_frames.clear();
                    pending_since = None;
                }
            } else if fsm.is_pending()
                && pending_since.is_some_and(|s| s.elapsed() >= PENDING_INTENT_TIMEOUT)
                && fsm.cancel_pending()
            {
                debug!(
                    frames = pending_touchpad_frames.len(),
                    "pending intent timeout reached; choosing pointer passthrough"
                );
                pending_since = None;
                for events in pending_touchpad_frames.drain(..) {
                    if let Err(e) = vtouchpad.forward(&events) {
                        warn!("virtual touchpad buffered forward failed: {e}");
                    }
                }
            }
            continue;
        }

        let batch = match input.poll_frames() {
            Ok(b) => b,
            Err(e) => {
                warn!("evdev read error: {e}");
                // On hot-unplug evdev returns ENODEV. Return Err so the
                // process exits non-zero and systemd's Restart=on-failure
                // restarts us.
                return Err(e);
            }
        };

        if batch.syn_dropped {
            warn!(
                has_active_input = batch.has_active_input,
                "evdev SYN_DROPPED — resyncing virtual touchpad and resetting FSM"
            );
            pending_touchpad_frames.clear();
            pending_since = None;
            fsm.reset_after_resync(&mut detector, batch.has_active_input);
            if !batch.resync_events.is_empty() {
                if let Err(e) = vtouchpad.forward(&batch.resync_events) {
                    warn!("virtual touchpad resync forward failed: {e}");
                }
            }
            last_packet_at = Instant::now();
            continue;
        }

        let frames = batch.frames;
        if frames.is_empty() {
            // No SYN_REPORT in this fetch (events were only partial).
            continue;
        }

        // Got at least one packet; reset the watchdog.
        last_packet_at = Instant::now();

        for pf in frames {
            // Snapshot pre-step state. Pending circular intent buffers
            // complete physical frames; capture discards them, while a
            // pointer/multi-touch decision replays them in original order.
            let prev_state = fsm.state();
            let action = fsm.step(&pf.frame, &mut detector, &config.scroll);
            let now_state = fsm.state();
            if prev_state != now_state {
                debug!(
                    from = ?prev_state,
                    to = ?now_state,
                    touches = pf.frame.touches.len(),
                    contact = pf.frame.contact,
                    buttons = pf.frame.buttons_pressed,
                    "fsm transition"
                );
            }

            match action {
                Action::None => {}
                Action::EmitWheelV(delta) => {
                    if let Err(e) = vwheel.emit_v(delta) {
                        warn!("uinput emit_v failed: {e}");
                    }
                    debug!(
                        v120 = delta.v120,
                        discrete = delta.discrete,
                        "emit vertical"
                    );
                }
                Action::EmitWheelH(delta) => {
                    if let Err(e) = vwheel.emit_h(delta) {
                        warn!("uinput emit_h failed: {e}");
                    }
                    debug!(
                        v120 = delta.v120,
                        discrete = delta.discrete,
                        "emit horizontal"
                    );
                }
            }

            match forwarding_decision(prev_state, now_state) {
                ForwardingDecision::Hold => {
                    pending_touchpad_frames.push(pf.events);
                    if pending_touchpad_frames.len() >= MAX_PENDING_TOUCHPAD_FRAMES
                        && fsm.cancel_pending()
                    {
                        debug!(
                            frames = pending_touchpad_frames.len(),
                            "pending intent buffer limit reached; choosing pointer passthrough"
                        );
                        for events in pending_touchpad_frames.drain(..) {
                            if let Err(e) = vtouchpad.forward(&events) {
                                warn!("virtual touchpad buffered forward failed: {e}");
                            }
                        }
                    }
                }
                ForwardingDecision::FlushHeld => {
                    pending_touchpad_frames.push(pf.events);
                    for events in pending_touchpad_frames.drain(..) {
                        if let Err(e) = vtouchpad.forward(&events) {
                            warn!("virtual touchpad buffered forward failed: {e}");
                        }
                    }
                }
                ForwardingDecision::DiscardHeld => pending_touchpad_frames.clear(),
                ForwardingDecision::Suppress => {}
                ForwardingDecision::Forward => {
                    debug_assert!(pending_touchpad_frames.is_empty());
                    if let Err(e) = vtouchpad.forward(&pf.events) {
                        warn!("virtual touchpad forward failed: {e}");
                    }
                }
            }

            if fsm.is_pending() {
                pending_since.get_or_insert_with(Instant::now);
            } else {
                pending_since = None;
            }
        }
    }

    info!("shutting down");
    // `Drop for InputDevice` releases EVIOCGRAB.
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ForwardingDecision {
    Forward,
    Hold,
    FlushHeld,
    DiscardHeld,
    Suppress,
}

fn forwarding_decision(previous: FsmState, current: FsmState) -> ForwardingDecision {
    let previous_holding = matches!(
        previous,
        FsmState::Moving { .. } | FsmState::Scrolling { locked: false, .. }
    );
    let current_holding = matches!(
        current,
        FsmState::Moving { .. } | FsmState::Scrolling { locked: false, .. }
    );
    let previous_scrolling = matches!(previous, FsmState::Scrolling { .. });
    let current_locked_scrolling = matches!(current, FsmState::Scrolling { locked: true, .. });

    if current_holding {
        ForwardingDecision::Hold
    } else if previous_holding
        && matches!(
            (previous, current),
            (
                FsmState::Moving { .. },
                FsmState::Passthrough | FsmState::MultiTouch | FsmState::Idle
            ) | (
                FsmState::Scrolling { locked: false, .. },
                FsmState::MultiTouch | FsmState::Passthrough
            )
        )
    {
        ForwardingDecision::FlushHeld
    } else if previous_holding {
        ForwardingDecision::DiscardHeld
    } else if previous_scrolling || current_locked_scrolling {
        ForwardingDecision::Suppress
    } else {
        ForwardingDecision::Forward
    }
}

fn init_tracing(config: &Config, debug_flag: bool) {
    let level = if debug_flag {
        "debug".to_string()
    } else {
        config.log.level.clone()
    };
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("letsnote_wheelpad={level}")));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .try_init();
}

fn sd_notify_ready() -> std::io::Result<()> {
    use libsystemd::daemon::{notify, NotifyState};
    notify(false, &[NotifyState::Ready])
        .map(|_| ())
        .map_err(|e| std::io::Error::other(e.to_string()))
}

fn setup_signalfd() -> Result<SignalFd> {
    let mut mask = SigSet::empty();
    mask.add(Signal::SIGTERM);
    mask.add(Signal::SIGINT);
    mask.add(Signal::SIGHUP);
    mask.thread_block()
        .map_err(|source| Error::Signal { source })?;
    SignalFd::with_flags(&mask, SfdFlags::SFD_NONBLOCK | SfdFlags::SFD_CLOEXEC)
        .map_err(|source| Error::Signal { source })
}

fn reload_scroll_config(config: &mut Config, config_path: &Path, trigger: &str) {
    match Config::load_if_exists(config_path) {
        Ok(Some(new_cfg)) => {
            config.scroll = new_cfg.scroll;
            info!(
                trigger,
                ?config_path,
                scroll = ?config.scroll,
                "reloaded scroll config"
            );
        }
        Ok(None) => {
            config.scroll = Config::default().scroll;
            info!(
                trigger,
                ?config_path,
                "config file missing; restored default scroll config"
            );
        }
        Err(e) => {
            warn!(
                trigger,
                ?config_path,
                "failed to reload config (keeping current settings): {e}"
            );
        }
    }
}

/// Watches the config file's parent directory via Linux `inotify` so both
/// in-place writes and atomic editor renames (temp file -> rename) trigger
/// live scroll-config reloads without polling.
struct ConfigWatcher {
    fd: OwnedFd,
    target_name: OsString,
}

impl ConfigWatcher {
    fn new(config_path: &Path) -> Option<Self> {
        let target_name = config_path.file_name()?.to_os_string();
        let parent = match config_path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let c_parent = CString::new(parent.as_os_str().as_bytes()).ok()?;

        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            warn!(
                "inotify_init1 failed ({}); falling back to SIGHUP-only reload",
                std::io::Error::last_os_error()
            );
            return None;
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mask = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_CREATE | libc::IN_DELETE;
        let wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), c_parent.as_ptr(), mask) };
        if wd < 0 {
            debug!(
                ?parent,
                "inotify_add_watch failed ({}); live file watch disabled (SIGHUP still active)",
                std::io::Error::last_os_error()
            );
            return None;
        }
        Some(Self { fd, target_name })
    }

    fn as_raw_fd(&self) -> libc::c_int {
        self.fd.as_raw_fd()
    }

    /// Drain all queued inotify events and return `true` if any matched the
    /// target config filename.
    fn drain_config_changed(&self) -> bool {
        let mut buf = [0u8; 4096];
        let mut changed = false;
        let header_size = std::mem::size_of::<libc::inotify_event>();

        loop {
            let n = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
            let total = n as usize;
            let mut offset = 0;
            while offset + header_size <= total {
                let ev: libc::inotify_event =
                    unsafe { std::ptr::read_unaligned(buf.as_ptr().add(offset).cast()) };
                let name_start = offset + header_size;
                let name_end = (name_start + ev.len as usize).min(total);
                if ev.len > 0 && name_start < name_end {
                    let raw_name = &buf[name_start..name_end];
                    let nul_pos = raw_name
                        .iter()
                        .position(|&b| b == 0)
                        .unwrap_or(raw_name.len());
                    if OsStr::from_bytes(&raw_name[..nul_pos]) == self.target_name.as_os_str() {
                        changed = true;
                    }
                }
                offset = name_end;
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use letsnote_wheelpad::fsm::ScrollAxis;

    const PENDING: FsmState = FsmState::Moving { tracking_id: 10 };
    const EARLY_SCROLLING: FsmState = FsmState::Scrolling {
        tracking_id: 10,
        axis: ScrollAxis::Vertical,
        locked: false,
    };
    const LOCKED_SCROLLING: FsmState = FsmState::Scrolling {
        tracking_id: 10,
        axis: ScrollAxis::Vertical,
        locked: true,
    };

    #[test]
    fn pending_and_early_scroll_frames_are_held_then_discarded_once_locked() {
        assert_eq!(
            forwarding_decision(FsmState::Idle, PENDING),
            ForwardingDecision::Hold
        );
        assert_eq!(
            forwarding_decision(PENDING, PENDING),
            ForwardingDecision::Hold
        );
        assert_eq!(
            forwarding_decision(PENDING, EARLY_SCROLLING),
            ForwardingDecision::Hold
        );
        assert_eq!(
            forwarding_decision(EARLY_SCROLLING, EARLY_SCROLLING),
            ForwardingDecision::Hold
        );
        assert_eq!(
            forwarding_decision(EARLY_SCROLLING, LOCKED_SCROLLING),
            ForwardingDecision::DiscardHeld
        );
        assert_eq!(
            forwarding_decision(EARLY_SCROLLING, FsmState::Idle),
            ForwardingDecision::DiscardHeld
        );
        assert_eq!(
            forwarding_decision(LOCKED_SCROLLING, FsmState::Idle),
            ForwardingDecision::Suppress
        );
    }

    #[test]
    fn pending_and_early_scroll_frames_are_flushed_when_passthrough_or_multitouch_wins() {
        assert_eq!(
            forwarding_decision(PENDING, FsmState::Passthrough),
            ForwardingDecision::FlushHeld
        );
        assert_eq!(
            forwarding_decision(PENDING, FsmState::MultiTouch),
            ForwardingDecision::FlushHeld
        );
        assert_eq!(
            forwarding_decision(EARLY_SCROLLING, FsmState::MultiTouch),
            ForwardingDecision::FlushHeld
        );
        assert_eq!(
            forwarding_decision(EARLY_SCROLLING, FsmState::Passthrough),
            ForwardingDecision::FlushHeld
        );
        assert_eq!(
            forwarding_decision(PENDING, FsmState::Idle),
            ForwardingDecision::FlushHeld
        );
        assert_eq!(
            forwarding_decision(FsmState::Passthrough, FsmState::Passthrough),
            ForwardingDecision::Forward
        );
    }

    #[test]
    fn config_watcher_detects_direct_write_and_atomic_rename_only_for_target_file() {
        let dir = std::env::temp_dir().join(format!(
            "letsnote-wheelpad-inotify-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let cfg_path = dir.join("config.toml");
        let watcher = ConfigWatcher::new(&cfg_path).expect("inotify watch should succeed");

        // Writing an unrelated file in the same directory must not trigger reload.
        std::fs::write(dir.join("other.txt"), "ignore").unwrap();
        assert!(!watcher.drain_config_changed());

        // Direct in-place write to config.toml triggers reload.
        std::fs::write(&cfg_path, "[scroll]\nsensitivity = -4\n").unwrap();
        assert!(watcher.drain_config_changed());
        assert!(!watcher.drain_config_changed());

        // Atomic editor save (write temp file -> rename over config.toml) also triggers reload.
        let tmp_path = dir.join(".config.toml.tmp");
        std::fs::write(&tmp_path, "[scroll]\nsensitivity = -3\n").unwrap();
        assert!(!watcher.drain_config_changed());
        std::fs::rename(&tmp_path, &cfg_path).unwrap();
        assert!(watcher.drain_config_changed());

        let _ = std::fs::remove_dir_all(&dir);
    }
}

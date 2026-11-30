// Physical touchpad input — opens the evdev node, queries EVIOCGABS for
// center coordinates, and turns the raw event stream into TouchFrames at
// each SYN_REPORT.

use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use evdev::{AbsoluteAxisType, BusType, Device, EventType, InputEvent, Key};

use crate::detector::TouchSample;
use crate::error::{Error, Result};
use crate::fsm::{TouchFrame, TrackedTouch};

/// Maximum number of MT slots we track. The kernel exposes up to 10 in
/// practice; touchpads typically advertise 5. We sweep all slots when
/// rescanning for "lowest active" semantics, so the constant
/// only bounds the per-frame map size, not gesture logic.
const MAX_MT_SLOTS: usize = 16;

const BTN_LEFT_BIT: u8 = 1 << 0;
const BTN_RIGHT_BIT: u8 = 1 << 1;
const BTN_MIDDLE_BIT: u8 = 1 << 2;

fn mouse_button_bit(code: u16) -> u8 {
    if code == Key::BTN_LEFT.code() {
        BTN_LEFT_BIT
    } else if code == Key::BTN_RIGHT.code() {
        BTN_RIGHT_BIT
    } else if code == Key::BTN_MIDDLE.code() {
        BTN_MIDDLE_BIT
    } else {
        0
    }
}

fn mouse_buttons_from_key_state(keys: &evdev::AttributeSetRef<Key>) -> u8 {
    let mut bits = 0;
    if keys.contains(Key::BTN_LEFT) {
        bits |= BTN_LEFT_BIT;
    }
    if keys.contains(Key::BTN_RIGHT) {
        bits |= BTN_RIGHT_BIT;
    }
    if keys.contains(Key::BTN_MIDDLE) {
        bits |= BTN_MIDDLE_BIT;
    }
    bits
}

pub struct InputDevice {
    pub device: Device,
    pub abs_x_min: i32,
    pub abs_x_max: i32,
    pub abs_y_min: i32,
    pub abs_y_max: i32,
    pub center_x: i32,
    pub center_y: i32,
    pub radius: i32,
    num_slots: usize,
    assembler: FrameAssembler,
}

#[derive(Debug)]
struct FrameAssembler {
    /// Per-slot tracking IDs and last-seen (x, y). Slot index 0..MAX_MT_SLOTS-1.
    slots: [SlotState; MAX_MT_SLOTS],
    /// Current writing slot per ABS_MT_SLOT event.
    current_slot: usize,
    /// BTN_TOUCH summary; mirrors the kernel-reported any-finger-down state.
    contact: bool,
    /// Bitmask of currently pressed physical mouse buttons (LEFT/RIGHT/MIDDLE).
    buttons: u8,
    /// Whether the current in-progress frame already contains an ABS_MT_SLOT
    /// event (either from the kernel or injected by us).
    frame_has_mt_slot: bool,
    /// Set after `SYN_DROPPED`; discards trailing partial events until the
    /// next `SYN_REPORT` boundary per the Linux evdev protocol.
    dropping_until_syn: bool,
    /// Trailing events not yet terminated by SYN_REPORT.
    pending_events: Vec<InputEvent>,
}

/// Result of a single `InputDevice::poll_frames()` call.
pub struct PollBatch {
    pub frames: Vec<PhysicalFrame>,
    /// `true` if `SYN_DROPPED` occurred during this fetch and the device
    /// state was resynchronized from the kernel.
    pub syn_dropped: bool,
    /// Synthetic state-synchronization events to forward to the virtual
    /// touchpad when `syn_dropped` is `true`.
    pub resync_events: Vec<InputEvent>,
    /// Whether any physical contact or mouse button is active after resync.
    pub has_active_input: bool,
}

#[derive(Clone, Copy, Debug)]
struct SlotState {
    /// `-1` means inactive (kernel convention).
    tracking_id: i32,
    x: i32,
    y: i32,
}

/// One SYN_REPORT-bounded batch of physical events plus the
/// high-level frame assembled from them.
pub struct PhysicalFrame {
    pub frame: TouchFrame,
    /// All events from the underlying fetch, in original order.
    /// Forwarded verbatim to the virtual touchpad (minus the trailing
    /// SYN_REPORT, which `emit()` re-inserts).
    pub events: Vec<InputEvent>,
}

impl Drop for InputDevice {
    /// Panic-safe ungrab. The kernel releases EVIOCGRAB on FD close
    /// regardless, but explicitly calling ungrab here means the
    /// release happens deterministically during unwind, before the
    /// FD's file struct is reaped — closing the race where a daemon
    /// restart tries to re-grab before the kernel has finalized the
    /// old FD.
    fn drop(&mut self) {
        let _ = self.device.ungrab();
    }
}

impl InputDevice {
    /// Open the device at `path` and validate required capabilities.
    pub fn open(path: &Path) -> Result<Self> {
        let device = Device::open(path).map_err(|source| Error::EvdevOpen {
            path: path.to_path_buf(),
            source,
        })?;

        // Required capabilities.
        let abs = device.supported_absolute_axes();
        let keys = device.supported_keys();
        let has_x = abs.is_some_and(|a| a.contains(AbsoluteAxisType::ABS_MT_POSITION_X));
        let has_y = abs.is_some_and(|a| a.contains(AbsoluteAxisType::ABS_MT_POSITION_Y));
        let has_touch = keys.is_some_and(|k| k.contains(Key::BTN_TOUCH));
        if !has_x {
            return Err(Error::EvdevMissingCap {
                path: path.to_path_buf(),
                capability: "ABS_MT_POSITION_X",
            });
        }
        if !has_y {
            return Err(Error::EvdevMissingCap {
                path: path.to_path_buf(),
                capability: "ABS_MT_POSITION_Y",
            });
        }
        if !has_touch {
            return Err(Error::EvdevMissingCap {
                path: path.to_path_buf(),
                capability: "BTN_TOUCH",
            });
        }

        let abs_state = device
            .get_abs_state()
            .map_err(|source| Error::EvdevRead { source })?;
        let xi = abs_state[AbsoluteAxisType::ABS_MT_POSITION_X.0 as usize];
        let yi = abs_state[AbsoluteAxisType::ABS_MT_POSITION_Y.0 as usize];
        let abs_x_min = xi.minimum;
        let abs_x_max = xi.maximum;
        let abs_y_min = yi.minimum;
        let abs_y_max = yi.maximum;
        let center_x = (abs_x_min + abs_x_max) / 2;
        let center_y = (abs_y_min + abs_y_max) / 2;
        let radius = ((abs_x_max - abs_x_min).min(abs_y_max - abs_y_min) / 2).max(1);

        let has_slot = abs.is_some_and(|a| a.contains(AbsoluteAxisType::ABS_MT_SLOT));
        let (current_slot, num_slots) = if has_slot {
            let slot_info = abs_state[AbsoluteAxisType::ABS_MT_SLOT.0 as usize];
            let count = (slot_info.maximum - slot_info.minimum + 1)
                .clamp(1, MAX_MT_SLOTS as i32) as usize;
            (slot_info.value.max(0) as usize, count)
        } else {
            (0, 1)
        };
        let key_state = device.get_key_state().ok();
        let contact = key_state
            .as_ref()
            .is_some_and(|k| k.contains(Key::BTN_TOUCH));
        let buttons = key_state
            .as_deref()
            .map_or(0, mouse_buttons_from_key_state);

        Ok(Self {
            device,
            abs_x_min,
            abs_x_max,
            abs_y_min,
            abs_y_max,
            center_x,
            center_y,
            radius,
            num_slots,
            assembler: FrameAssembler::new(current_slot, contact, buttons),
        })
    }

    /// Find a physical touchpad whose name matches `regex`. Skips virtual
    /// uinput devices (such as our own mirrored touchpad) and companion
    /// event nodes that lack multitouch touchpad capabilities.
    pub fn find_by_name(regex_str: &str) -> Result<PathBuf> {
        let re = regex::Regex::new(regex_str).map_err(|source| Error::RegexInvalid {
            pattern: regex_str.to_string(),
            source,
        })?;
        let mut devices: Vec<(PathBuf, Device)> = evdev::enumerate().collect();
        devices.sort_by(|(a, _), (b, _)| a.cmp(b));
        for (path, device) in devices {
            if device.input_id().bus_type() == BusType::BUS_VIRTUAL {
                continue;
            }
            if !has_touchpad_capabilities(&device) {
                continue;
            }
            if let Some(name) = device.name() {
                if re.is_match(name) {
                    return Ok(path);
                }
            }
        }
        Err(Error::DeviceNotFound {
            regex: regex_str.to_string(),
        })
    }

    /// Query the kernel for whether `BTN_TOUCH` is still physically pressed.
    /// If no finger is down in the kernel, clears any stale internal slot
    /// and contact state.
    pub fn verify_active_contact(&mut self) -> bool {
        let key_state = self.device.get_key_state().ok();
        if let Some(keys) = key_state.as_deref() {
            self.assembler.buttons = mouse_buttons_from_key_state(keys);
        }
        let still_down = key_state
            .as_ref()
            .is_some_and(|k| k.contains(Key::BTN_TOUCH));
        if !still_down {
            self.assembler.clear_contact_state();
        }
        still_down
    }

    /// Block until events are available, then return ALL complete
    /// SYN_REPORT-bounded frames from this fetch. If the daemon was
    /// briefly descheduled and the kernel has buffered multiple
    /// frames, every one is returned so the caller can step the FSM
    /// and forward to the virtual touchpad per-frame — gluing N
    /// kernel batches into one virtual batch loses per-frame timing
    /// and corrupts libinput's state.
    ///
    /// If `SYN_DROPPED` occurred in this fetch, internal slot/button/contact
    /// state is resynchronized from the kernel via `EVIOCGMTSLOTS` /
    /// `EVIOCGKEY` / `EVIOCGABS` and synthetic resync events are returned so
    /// the caller can bring the virtual touchpad and FSM back into sync.
    pub fn poll_frames(&mut self) -> Result<PollBatch> {
        let events: Vec<InputEvent> = self
            .device
            .fetch_events()
            .map_err(|source| Error::EvdevRead { source })?
            .collect();
        let mut dropped = false;
        let frames = self.assembler.ingest_events(events, &mut dropped);
        if dropped {
            let resync_events = self.resync_from_kernel();
            let has_active_input = self.assembler.contact
                || self.assembler.buttons != 0
                || self.assembler.slots.iter().any(|s| s.tracking_id != -1);
            return Ok(PollBatch {
                frames: Vec::new(),
                syn_dropped: true,
                resync_events,
                has_active_input,
            });
        }
        Ok(PollBatch {
            frames,
            syn_dropped: false,
            resync_events: Vec::new(),
            has_active_input: false,
        })
    }

    /// Rebuild `FrameAssembler` state from the kernel after `SYN_DROPPED`
    /// and construct a synchronization event batch for the virtual touchpad.
    fn resync_from_kernel(&mut self) -> Vec<InputEvent> {
        let key_state = self.device.get_key_state().ok();
        let contact = key_state
            .as_ref()
            .is_some_and(|k| k.contains(Key::BTN_TOUCH));
        let buttons = key_state
            .as_deref()
            .map_or(0, mouse_buttons_from_key_state);

        self.assembler.contact = contact;
        self.assembler.buttons = buttons;
        self.assembler.frame_has_mt_slot = false;
        self.assembler.pending_events.clear();

        if let Ok(abs_state) = self.device.get_abs_state() {
            if self
                .device
                .supported_absolute_axes()
                .is_some_and(|a| a.contains(AbsoluteAxisType::ABS_MT_SLOT))
            {
                self.assembler.current_slot =
                    abs_state[AbsoluteAxisType::ABS_MT_SLOT.0 as usize]
                        .value
                        .max(0) as usize;
            }
        }

        // Clear all slots first, then populate active slots from EVIOCGMTSLOTS.
        for slot in &mut self.assembler.slots {
            slot.tracking_id = -1;
        }
        let fd = self.device.as_raw_fd();
        let tids = query_mt_slots(fd, AbsoluteAxisType::ABS_MT_TRACKING_ID, self.num_slots);
        let xs = query_mt_slots(fd, AbsoluteAxisType::ABS_MT_POSITION_X, self.num_slots);
        let ys = query_mt_slots(fd, AbsoluteAxisType::ABS_MT_POSITION_Y, self.num_slots);
        if let Some(tids) = tids {
            for (i, &tid) in tids.iter().enumerate().take(self.num_slots) {
                self.assembler.slots[i].tracking_id = tid;
                if let Some(ref xs) = xs {
                    self.assembler.slots[i].x = xs[i];
                }
                if let Some(ref ys) = ys {
                    self.assembler.slots[i].y = ys[i];
                }
            }
        }

        // Build synthetic synchronization events for the virtual touchpad.
        // Kernel uinput suppresses unchanged values automatically, so emitting
        // the full current truth brings libinput back into exact sync.
        let mut events = Vec::new();
        for i in 0..self.num_slots {
            let slot = self.assembler.slots[i];
            events.push(InputEvent::new(
                EventType::ABSOLUTE,
                AbsoluteAxisType::ABS_MT_SLOT.0,
                i as i32,
            ));
            events.push(InputEvent::new(
                EventType::ABSOLUTE,
                AbsoluteAxisType::ABS_MT_TRACKING_ID.0,
                slot.tracking_id,
            ));
            if slot.tracking_id != -1 {
                events.push(InputEvent::new(
                    EventType::ABSOLUTE,
                    AbsoluteAxisType::ABS_MT_POSITION_X.0,
                    slot.x,
                ));
                events.push(InputEvent::new(
                    EventType::ABSOLUTE,
                    AbsoluteAxisType::ABS_MT_POSITION_Y.0,
                    slot.y,
                ));
            }
        }
        if self.assembler.current_slot < MAX_MT_SLOTS {
            events.push(InputEvent::new(
                EventType::ABSOLUTE,
                AbsoluteAxisType::ABS_MT_SLOT.0,
                self.assembler.current_slot as i32,
            ));
        }

        let supported_keys = self.device.supported_keys();
        let sync_keys = [
            Key::BTN_TOUCH,
            Key::BTN_LEFT,
            Key::BTN_RIGHT,
            Key::BTN_MIDDLE,
            Key::BTN_TOOL_FINGER,
            Key::BTN_TOOL_DOUBLETAP,
            Key::BTN_TOOL_TRIPLETAP,
            Key::BTN_TOOL_QUADTAP,
            Key::BTN_TOOL_QUINTTAP,
        ];
        for key in sync_keys {
            if supported_keys.is_some_and(|k| k.contains(key)) {
                let pressed = key_state.as_ref().is_some_and(|k| k.contains(key));
                events.push(InputEvent::new(EventType::KEY, key.code(), pressed as i32));
            }
        }

        events
    }
}

/// Query per-slot values for `axis` via Linux's `EVIOCGMTSLOTS` ioctl.
/// Returns `None` if the device does not support `EVIOCGMTSLOTS` or the
/// ioctl fails.
fn query_mt_slots(fd: libc::c_int, axis: AbsoluteAxisType, num_slots: usize) -> Option<Vec<i32>> {
    #[repr(C)]
    struct MtSlotsRequest {
        code: u32,
        values: [i32; MAX_MT_SLOTS],
    }

    let count = num_slots.min(MAX_MT_SLOTS);
    let mut req = MtSlotsRequest {
        code: axis.0 as u32,
        values: [-1; MAX_MT_SLOTS],
    };
    let len = std::mem::size_of::<u32>() + count * std::mem::size_of::<i32>();
    // EVIOCGMTSLOTS(len) = _IOC(_IOC_READ, 'E', 0x0a, len)
    let request = nix::request_code_read!(b'E', 0x0a, len);
    let rc = unsafe { libc::ioctl(fd, request as libc::Ioctl, &mut req as *mut MtSlotsRequest) };
    if rc < 0 {
        None
    } else {
        Some(req.values[..count].to_vec())
    }
}

impl FrameAssembler {
    fn new(current_slot: usize, contact: bool, buttons: u8) -> Self {
        Self {
            slots: [SlotState {
                tracking_id: -1,
                x: 0,
                y: 0,
            }; MAX_MT_SLOTS],
            current_slot,
            contact,
            buttons,
            frame_has_mt_slot: false,
            dropping_until_syn: false,
            pending_events: Vec::new(),
        }
    }

    fn clear_contact_state(&mut self) {
        self.contact = false;
        self.frame_has_mt_slot = false;
        self.dropping_until_syn = false;
        for slot in &mut self.slots {
            slot.tracking_id = -1;
        }
        self.pending_events.clear();
    }

    fn ingest_events<I>(&mut self, events: I, syn_dropped: &mut bool) -> Vec<PhysicalFrame>
    where
        I: IntoIterator<Item = InputEvent>,
    {
        let mut frames: Vec<PhysicalFrame> = Vec::new();
        for ev in events {
            if ev.event_type() == EventType::SYNCHRONIZATION && ev.code() == 3 {
                // SYN_DROPPED: kernel ring buffer overflowed. Discard the
                // incomplete batch AND every trailing event up through the
                // next SYN_REPORT per the Linux evdev protocol.
                *syn_dropped = true;
                self.dropping_until_syn = true;
                self.frame_has_mt_slot = false;
                self.pending_events.clear();
                continue;
            }
            if self.dropping_until_syn {
                if ev.event_type() == EventType::SYNCHRONIZATION && ev.code() == 0 {
                    self.dropping_until_syn = false;
                }
                continue;
            }
            if ev.event_type() == EventType::ABSOLUTE {
                let axis = AbsoluteAxisType(ev.code());
                if axis == AbsoluteAxisType::ABS_MT_SLOT {
                    self.frame_has_mt_slot = true;
                } else if !self.frame_has_mt_slot
                    && is_per_slot_mt_axis(axis)
                    && self.current_slot < MAX_MT_SLOTS
                {
                    // Inject the active slot before the first per-slot MT axis
                    // in this frame if the kernel omitted ABS_MT_SLOT via
                    // delta-compression (even when non-MT events like
                    // MSC_TIMESTAMP or BTN_TOUCH preceded it). This keeps the
                    // virtual touchpad's slot selection aligned after earlier
                    // suppressed gestures.
                    self.pending_events.push(InputEvent::new(
                        EventType::ABSOLUTE,
                        AbsoluteAxisType::ABS_MT_SLOT.0,
                        self.current_slot as i32,
                    ));
                    self.frame_has_mt_slot = true;
                }
            }
            self.pending_events.push(ev);
            match ev.event_type() {
                EventType::ABSOLUTE => self.apply_abs(ev.code(), ev.value()),
                EventType::KEY if ev.code() == Key::BTN_TOUCH.code() => {
                    self.contact = ev.value() != 0;
                }
                EventType::KEY => {
                    let bit = mouse_button_bit(ev.code());
                    if bit != 0 {
                        if ev.value() != 0 {
                            self.buttons |= bit;
                        } else {
                            self.buttons &= !bit;
                        }
                    }
                }
                EventType::SYNCHRONIZATION if ev.code() == 0 => {
                    self.frame_has_mt_slot = false;
                    let frame = self.assemble_frame();
                    frames.push(PhysicalFrame {
                        frame,
                        events: std::mem::take(&mut self.pending_events),
                    });
                }
                _ => {}
            }
        }
        frames
    }

    fn apply_abs(&mut self, code: u16, value: i32) {
        let axis = AbsoluteAxisType(code);
        match axis {
            AbsoluteAxisType::ABS_MT_SLOT => {
                // Always update `current_slot` so out-of-range slot indices
                // are ignored by the `< MAX_MT_SLOTS` guards below instead
                // of overwriting the previously selected valid slot.
                self.current_slot = value as usize;
            }
            AbsoluteAxisType::ABS_MT_TRACKING_ID => {
                let slot = self.current_slot;
                if slot < MAX_MT_SLOTS {
                    self.slots[slot].tracking_id = value;
                }
            }
            AbsoluteAxisType::ABS_MT_POSITION_X => {
                let slot = self.current_slot;
                if slot < MAX_MT_SLOTS {
                    self.slots[slot].x = value;
                }
            }
            AbsoluteAxisType::ABS_MT_POSITION_Y => {
                let slot = self.current_slot;
                if slot < MAX_MT_SLOTS {
                    self.slots[slot].y = value;
                }
            }
            // Some pads also expose ABS_X / ABS_Y for the primary touch.
            // We deliberately ignore those — MT axes are authoritative.
            _ => {}
        }
    }

    fn assemble_frame(&mut self) -> TouchFrame {
        // Keep every active slot so the FSM can arbitrate one-finger
        // circular scrolling against two- and multi-finger libinput
        // gestures, and lock a captured gesture to its tracking ID.
        let touches = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, state)| state.tracking_id != -1)
            .map(|(slot, state)| TrackedTouch {
                slot,
                tracking_id: state.tracking_id,
                pos: TouchSample {
                    x: state.x,
                    y: state.y,
                },
            })
            .collect();
        TouchFrame {
            contact: self.contact,
            buttons_pressed: self.buttons != 0,
            touches,
        }
    }
}

fn has_touchpad_capabilities(device: &Device) -> bool {
    let abs = device.supported_absolute_axes();
    let keys = device.supported_keys();
    abs.is_some_and(|a| {
        a.contains(AbsoluteAxisType::ABS_MT_POSITION_X)
            && a.contains(AbsoluteAxisType::ABS_MT_POSITION_Y)
    }) && keys.is_some_and(|k| k.contains(Key::BTN_TOUCH))
}

fn is_per_slot_mt_axis(axis: AbsoluteAxisType) -> bool {
    matches!(
        axis,
        AbsoluteAxisType::ABS_MT_TOUCH_MAJOR
            | AbsoluteAxisType::ABS_MT_TOUCH_MINOR
            | AbsoluteAxisType::ABS_MT_WIDTH_MAJOR
            | AbsoluteAxisType::ABS_MT_WIDTH_MINOR
            | AbsoluteAxisType::ABS_MT_ORIENTATION
            | AbsoluteAxisType::ABS_MT_POSITION_X
            | AbsoluteAxisType::ABS_MT_POSITION_Y
            | AbsoluteAxisType::ABS_MT_TOOL_TYPE
            | AbsoluteAxisType::ABS_MT_BLOB_ID
            | AbsoluteAxisType::ABS_MT_TRACKING_ID
            | AbsoluteAxisType::ABS_MT_PRESSURE
            | AbsoluteAxisType::ABS_MT_DISTANCE
            | AbsoluteAxisType::ABS_MT_TOOL_X
            | AbsoluteAxisType::ABS_MT_TOOL_Y
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn syn_report() -> InputEvent {
        InputEvent::new(EventType::SYNCHRONIZATION, 0, 0)
    }

    #[test]
    fn out_of_bounds_slot_does_not_corrupt_previous_slot() {
        let mut asm = FrameAssembler::new(0, false, 0);
        let mut dropped = false;
        let frames = asm.ingest_events(
            [
                InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_MT_SLOT.0, 0),
                InputEvent::new(
                    EventType::ABSOLUTE,
                    AbsoluteAxisType::ABS_MT_TRACKING_ID.0,
                    42,
                ),
                InputEvent::new(
                    EventType::ABSOLUTE,
                    AbsoluteAxisType::ABS_MT_POSITION_X.0,
                    500,
                ),
                InputEvent::new(
                    EventType::ABSOLUTE,
                    AbsoluteAxisType::ABS_MT_POSITION_Y.0,
                    600,
                ),
                // Out-of-range slot 20 must not overwrite slot 0.
                InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_MT_SLOT.0, 20),
                InputEvent::new(
                    EventType::ABSOLUTE,
                    AbsoluteAxisType::ABS_MT_TRACKING_ID.0,
                    -1,
                ),
                InputEvent::new(
                    EventType::ABSOLUTE,
                    AbsoluteAxisType::ABS_MT_POSITION_X.0,
                    999,
                ),
                InputEvent::new(EventType::KEY, Key::BTN_TOUCH.code(), 1),
                syn_report(),
            ],
            &mut dropped,
        );
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].frame.touches.len(), 1);
        assert_eq!(frames[0].frame.touches[0].slot, 0);
        assert_eq!(frames[0].frame.touches[0].tracking_id, 42);
        assert_eq!(
            frames[0].frame.touches[0].pos,
            TouchSample { x: 500, y: 600 }
        );
    }

    #[test]
    fn trailing_events_without_syn_report_are_retained_for_next_frame() {
        let mut asm = FrameAssembler::new(0, false, 0);
        let mut dropped = false;

        let partial = asm.ingest_events(
            [
                InputEvent::new(
                    EventType::ABSOLUTE,
                    AbsoluteAxisType::ABS_MT_TRACKING_ID.0,
                    7,
                ),
                InputEvent::new(
                    EventType::ABSOLUTE,
                    AbsoluteAxisType::ABS_MT_POSITION_X.0,
                    300,
                ),
            ],
            &mut dropped,
        );
        assert!(partial.is_empty());

        let completed = asm.ingest_events(
            [
                InputEvent::new(
                    EventType::ABSOLUTE,
                    AbsoluteAxisType::ABS_MT_POSITION_Y.0,
                    400,
                ),
                InputEvent::new(EventType::KEY, Key::BTN_TOUCH.code(), 1),
                syn_report(),
            ],
            &mut dropped,
        );
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].frame.touches.len(), 1);
        assert_eq!(
            completed[0].frame.touches[0].pos,
            TouchSample { x: 300, y: 400 }
        );
        // Prepended ABS_MT_SLOT + 4 original events + SYN_REPORT = 6 events.
        assert_eq!(completed[0].events.len(), 6);
    }

    #[test]
    fn delta_compressed_frame_prepends_active_slot() {
        let mut asm = FrameAssembler::new(1, true, 0);
        let mut dropped = false;
        let frames = asm.ingest_events(
            [
                InputEvent::new(
                    EventType::ABSOLUTE,
                    AbsoluteAxisType::ABS_MT_TRACKING_ID.0,
                    99,
                ),
                syn_report(),
            ],
            &mut dropped,
        );
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].events[0].event_type(), EventType::ABSOLUTE);
        assert_eq!(frames[0].events[0].code(), AbsoluteAxisType::ABS_MT_SLOT.0);
        assert_eq!(frames[0].events[0].value(), 1);
    }

    #[test]
    fn delta_compressed_frame_after_msc_timestamp_still_injects_active_slot() {
        let mut asm = FrameAssembler::new(1, true, 0);
        let mut dropped = false;
        let frames = asm.ingest_events(
            [
                // MSC_TIMESTAMP (type 4, code 5) arrives before MT axes.
                InputEvent::new(EventType::MISC, 5, 12345),
                InputEvent::new(
                    EventType::ABSOLUTE,
                    AbsoluteAxisType::ABS_MT_POSITION_X.0,
                    420,
                ),
                syn_report(),
            ],
            &mut dropped,
        );
        assert_eq!(frames.len(), 1);
        // Expected order: MSC_TIMESTAMP, injected ABS_MT_SLOT=1, ABS_MT_POSITION_X, SYN_REPORT.
        assert_eq!(frames[0].events.len(), 4);
        assert_eq!(frames[0].events[0].event_type(), EventType::MISC);
        assert_eq!(frames[0].events[1].event_type(), EventType::ABSOLUTE);
        assert_eq!(frames[0].events[1].code(), AbsoluteAxisType::ABS_MT_SLOT.0);
        assert_eq!(frames[0].events[1].value(), 1);
        assert_eq!(
            frames[0].events[2].code(),
            AbsoluteAxisType::ABS_MT_POSITION_X.0
        );
    }

    #[test]
    fn tracks_physical_mouse_button_press_and_release() {
        let mut asm = FrameAssembler::new(0, false, 0);
        let mut dropped = false;
        let frames = asm.ingest_events(
            [
                InputEvent::new(EventType::KEY, Key::BTN_LEFT.code(), 1),
                syn_report(),
                InputEvent::new(EventType::KEY, Key::BTN_RIGHT.code(), 1),
                syn_report(),
                InputEvent::new(EventType::KEY, Key::BTN_LEFT.code(), 0),
                syn_report(),
                InputEvent::new(EventType::KEY, Key::BTN_RIGHT.code(), 0),
                syn_report(),
            ],
            &mut dropped,
        );
        assert_eq!(frames.len(), 4);
        assert!(frames[0].frame.buttons_pressed);
        assert!(frames[1].frame.buttons_pressed);
        assert!(frames[2].frame.buttons_pressed);
        assert!(!frames[3].frame.buttons_pressed);
    }

    #[test]
    fn syn_dropped_discards_incomplete_events_until_next_syn_report() {
        let mut asm = FrameAssembler::new(0, false, 0);
        let mut dropped = false;
        let frames = asm.ingest_events(
            [
                // Partial events before SYN_DROPPED.
                InputEvent::new(
                    EventType::ABSOLUTE,
                    AbsoluteAxisType::ABS_MT_TRACKING_ID.0,
                    11,
                ),
                // SYN_DROPPED (code 3).
                InputEvent::new(EventType::SYNCHRONIZATION, 3, 0),
                // Trailing partial events belonging to the dropped batch.
                InputEvent::new(
                    EventType::ABSOLUTE,
                    AbsoluteAxisType::ABS_MT_POSITION_X.0,
                    999,
                ),
                syn_report(),
                // First complete frame after recovery.
                InputEvent::new(
                    EventType::ABSOLUTE,
                    AbsoluteAxisType::ABS_MT_TRACKING_ID.0,
                    22,
                ),
                InputEvent::new(
                    EventType::ABSOLUTE,
                    AbsoluteAxisType::ABS_MT_POSITION_X.0,
                    300,
                ),
                InputEvent::new(
                    EventType::ABSOLUTE,
                    AbsoluteAxisType::ABS_MT_POSITION_Y.0,
                    400,
                ),
                InputEvent::new(EventType::KEY, Key::BTN_TOUCH.code(), 1),
                syn_report(),
            ],
            &mut dropped,
        );
        assert!(dropped);
        // Only the post-recovery frame is emitted; the incomplete dropped frame is discarded.
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].frame.touches.len(), 1);
        assert_eq!(frames[0].frame.touches[0].tracking_id, 22);
        assert_eq!(
            frames[0].frame.touches[0].pos,
            TouchSample { x: 300, y: 400 }
        );
    }
}

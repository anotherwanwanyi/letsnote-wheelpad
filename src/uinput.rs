// Virtual devices created via /dev/uinput.
//
// We expose TWO virtual devices:
//
// 1. UinputWheel — virtual mouse wheel that carries REL_WHEEL{,_HI_RES}
//    and REL_HWHEEL{,_HI_RES}. This is where smooth v120 deltas and their
//    legacy whole-notch approximations come out.
//
// 2. UinputTouchpad — virtual touchpad that mirrors the physical pad's
//    capabilities. We grab the physical pad permanently at startup and
//    forward its events through this device. Candidate circular frames
//    are held until classified: replayed for pointer/multi-touch input,
//    or discarded when circular scrolling captures the contact. Libinput
//    attaches to the virtual pad only, so it can never have stale state
//    from a transient grab/ungrab cycle.

use std::path::Path;

use evdev::{
    uinput::{VirtualDevice, VirtualDeviceBuilder},
    AbsInfo, AttributeSet, BusType, Device, EventType, InputEvent, InputId, Key, PropType,
    RelativeAxisType, UinputAbsSetup,
};
use tracing::warn;

use crate::detector::WheelDelta;
use crate::error::{Error, Result};

// --- Wheel device --------------------------------------------------------

const WHEEL_NAME: &str = "Let's Note WheelPad (virtual wheel)";
const VENDOR_ID: u16 = 0x6c6e; // ASCII "ln"
const WHEEL_PRODUCT_ID: u16 = 0x7770; // ASCII "wp"
const VERSION: u16 = 1;

pub struct UinputWheel {
    dev: VirtualDevice,
}

impl UinputWheel {
    pub fn create() -> Result<Self> {
        if !Path::new("/dev/uinput").exists() {
            return Err(Error::UinputMissing);
        }

        let mut rel = AttributeSet::<RelativeAxisType>::new();
        rel.insert(RelativeAxisType::REL_X);
        rel.insert(RelativeAxisType::REL_Y);
        rel.insert(RelativeAxisType::REL_WHEEL);
        rel.insert(RelativeAxisType::REL_WHEEL_HI_RES);
        rel.insert(RelativeAxisType::REL_HWHEEL);
        rel.insert(RelativeAxisType::REL_HWHEEL_HI_RES);

        // Advertise standard mouse buttons alongside REL_X/REL_Y so udev
        // tags the virtual device with ID_INPUT_MOUSE=1 on both Wayland
        // and X11 (xf86-input-libinput MatchIsPointer).
        let mut keys = AttributeSet::<Key>::new();
        keys.insert(Key::BTN_LEFT);
        keys.insert(Key::BTN_RIGHT);
        keys.insert(Key::BTN_MIDDLE);

        let dev = VirtualDeviceBuilder::new()
            .map_err(|source| Error::UinputCreate { source })?
            .name(WHEEL_NAME)
            .input_id(InputId::new(
                BusType::BUS_VIRTUAL,
                VENDOR_ID,
                WHEEL_PRODUCT_ID,
                VERSION,
            ))
            .with_keys(&keys)
            .map_err(|source| Error::UinputCreate { source })?
            .with_relative_axes(&rel)
            .map_err(|source| Error::UinputCreate { source })?
            .build()
            .map_err(|source| Error::UinputCreate { source })?;

        Ok(Self { dev })
    }

    /// Emit vertical high-resolution movement plus its legacy whole-notch
    /// approximation. Positive values scroll up (libinput convention).
    pub fn emit_v(&mut self, delta: WheelDelta) -> Result<()> {
        self.emit_axis(
            delta,
            RelativeAxisType::REL_WHEEL,
            RelativeAxisType::REL_WHEEL_HI_RES,
        )
    }

    /// Emit horizontal high-resolution movement plus its legacy whole-notch
    /// approximation. Positive values scroll right.
    pub fn emit_h(&mut self, delta: WheelDelta) -> Result<()> {
        self.emit_axis(
            delta,
            RelativeAxisType::REL_HWHEEL,
            RelativeAxisType::REL_HWHEEL_HI_RES,
        )
    }

    fn emit_axis(
        &mut self,
        delta: WheelDelta,
        axis: RelativeAxisType,
        axis_hi_res: RelativeAxisType,
    ) -> Result<()> {
        let events = prepare_wheel_events(delta, axis, axis_hi_res);
        if events.is_empty() {
            return Ok(());
        }
        self.dev
            .emit(&events)
            .map_err(|source| Error::UinputWrite { source })
    }
}

fn prepare_wheel_events(
    delta: WheelDelta,
    axis: RelativeAxisType,
    axis_hi_res: RelativeAxisType,
) -> Vec<InputEvent> {
    let mut events = Vec::with_capacity(2);
    if delta.v120 != 0 {
        events.push(InputEvent::new(
            EventType::RELATIVE,
            axis_hi_res.0,
            delta.v120,
        ));
    }
    if delta.discrete != 0 {
        events.push(InputEvent::new(EventType::RELATIVE, axis.0, delta.discrete));
    }
    events
}

// --- Touchpad passthrough device -----------------------------------------

const TOUCHPAD_PRODUCT_ID: u16 = 0x7470; // ASCII "tp"
/// Linux `UINPUT_MAX_NAME_SIZE` is 80 bytes including the NUL terminator.
const UINPUT_MAX_NAME_BYTES: usize = 79;
const VIRTUAL_TOUCHPAD_SUFFIX: &str = " (letsnote-wheelpad)";

fn format_virtual_touchpad_name(physical_name: &str) -> String {
    let max_prefix = UINPUT_MAX_NAME_BYTES.saturating_sub(VIRTUAL_TOUCHPAD_SUFFIX.len());
    let mut end = physical_name.len().min(max_prefix);
    while end > 0 && !physical_name.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &physical_name[..end], VIRTUAL_TOUCHPAD_SUFFIX)
}

pub struct UinputTouchpad {
    dev: VirtualDevice,
}

impl UinputTouchpad {
    /// Construct a virtual touchpad that mirrors `physical`'s
    /// capabilities. The virtual device borrows the physical pad's
    /// name (with a suffix) so libinput's name-regex quirks keep
    /// matching, but uses a distinct vendor/product so libinput
    /// classifies it as a separate device.
    pub fn create_from_physical(physical: &Device) -> Result<Self> {
        if !Path::new("/dev/uinput").exists() {
            return Err(Error::UinputMissing);
        }

        let name = format_virtual_touchpad_name(physical.name().unwrap_or("Touchpad"));
        let mut builder = VirtualDeviceBuilder::new()
            .map_err(|source| Error::UinputCreate { source })?
            .name(&name)
            .input_id(InputId::new(
                BusType::BUS_VIRTUAL,
                VENDOR_ID,
                TOUCHPAD_PRODUCT_ID,
                VERSION,
            ));

        // Mirror EV_KEY codes (BTN_TOUCH, BTN_TOOL_FINGER, BTN_LEFT, …).
        if let Some(keys) = physical.supported_keys() {
            builder = builder
                .with_keys(keys)
                .map_err(|source| Error::UinputCreate { source })?;
        }

        // Mirror EV_REL (rare on touchpads, but cheap to copy).
        if let Some(rel) = physical.supported_relative_axes() {
            builder = builder
                .with_relative_axes(rel)
                .map_err(|source| Error::UinputCreate { source })?;
        }

        // Mirror EV_ABS. Each axis carries its own (min, max, flat,
        // resolution); we copy those so libinput's coordinate
        // interpretation matches, but set `fuzz` to 0 on the virtual
        // mirror because the kernel already defuzzed physical events once.
        if let Some(axes) = physical.supported_absolute_axes() {
            let abs_state = physical
                .get_abs_state()
                .map_err(|source| Error::EvdevRead { source })?;
            for axis in axes.iter() {
                let raw = abs_state[axis.0 as usize];
                let info = AbsInfo::new(
                    raw.value,
                    raw.minimum,
                    raw.maximum,
                    0,
                    raw.flat,
                    raw.resolution,
                );
                let setup = UinputAbsSetup::new(axis, info);
                builder = builder
                    .with_absolute_axis(&setup)
                    .map_err(|source| Error::UinputCreate { source })?;
            }
        }

        // Mirror EV_MSC (MSC_TIMESTAMP, MSC_SERIAL, …).
        if let Some(msc) = physical.misc_properties() {
            builder = builder
                .with_msc(msc)
                .map_err(|source| Error::UinputCreate { source })?;
        }

        // Mirror INPUT_PROP_* properties EXCEPT INPUT_PROP_SEMI_MT.
        // INPUT_PROP_POINTER and INPUT_PROP_BUTTONPAD are essential
        // for libinput to classify the virtual device as a touchpad
        // and a clickpad respectively — we want to keep those.
        // SEMI_MT advertises legacy semi-multi-touch, which makes
        // libinput downgrade multi-finger gesture handling; even if
        // the physical pad reports it (some older Synaptics firmware
        // does), our virtual pad delivers the events libinput's
        // full-MT path expects, so SEMI_MT only confuses things.
        let mut filtered_props = AttributeSet::<PropType>::new();
        for prop in physical.properties().iter() {
            if prop == PropType::SEMI_MT {
                warn!(
                    "filtering INPUT_PROP_SEMI_MT from virtual touchpad \
                     (would degrade libinput multi-finger handling)"
                );
                continue;
            }
            filtered_props.insert(prop);
        }
        builder = builder
            .with_properties(&filtered_props)
            .map_err(|source| Error::UinputCreate { source })?;

        let dev = builder
            .build()
            .map_err(|source| Error::UinputCreate { source })?;

        Ok(Self { dev })
    }

    /// Forward a batch of physical events to the virtual touchpad.
    /// The caller is responsible for deciding whether to forward at
    /// all (e.g., suppress while the FSM is in Scrolling).
    ///
    /// SYN_REPORTs in the input are stripped because `emit()` inserts
    /// its own.
    pub fn forward(&mut self, events: &[InputEvent]) -> Result<()> {
        let filtered: Vec<InputEvent> = events
            .iter()
            .copied()
            .filter(|ev| ev.event_type() != EventType::SYNCHRONIZATION)
            .collect();
        if filtered.is_empty() {
            return Ok(());
        }
        self.dev
            .emit(&filtered)
            .map_err(|source| Error::UinputWrite { source })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_wheel_update_emits_only_high_resolution_axis() {
        let events = prepare_wheel_events(
            WheelDelta {
                v120: 30,
                discrete: 0,
            },
            RelativeAxisType::REL_WHEEL,
            RelativeAxisType::REL_WHEEL_HI_RES,
        );

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].code(), RelativeAxisType::REL_WHEEL_HI_RES.0);
        assert_eq!(events[0].value(), 30);
    }

    #[test]
    fn whole_notch_update_emits_high_resolution_and_legacy_axes() {
        let events = prepare_wheel_events(
            WheelDelta {
                v120: 40,
                discrete: 1,
            },
            RelativeAxisType::REL_WHEEL,
            RelativeAxisType::REL_WHEEL_HI_RES,
        );

        assert_eq!(events.len(), 2);
        assert_eq!(events[0].code(), RelativeAxisType::REL_WHEEL_HI_RES.0);
        assert_eq!(events[0].value(), 40);
        assert_eq!(events[1].code(), RelativeAxisType::REL_WHEEL.0);
        assert_eq!(events[1].value(), 1);
    }

    #[test]
    fn virtual_touchpad_name_respects_uinput_max_len_and_utf8_boundaries() {
        let short = format_virtual_touchpad_name("Synaptics TM3562");
        assert_eq!(short, "Synaptics TM3562 (letsnote-wheelpad)");

        let long_utf8 = "触摸板".repeat(30); // 270 bytes of 3-byte UTF-8 chars
        let truncated = format_virtual_touchpad_name(&long_utf8);
        assert!(truncated.len() <= UINPUT_MAX_NAME_BYTES);
        assert!(truncated.ends_with(VIRTUAL_TOUCHPAD_SUFFIX));
    }
}

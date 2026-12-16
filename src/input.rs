//! Raw evdev readers. GPUI's Wayland backend has no tablet/touch support,
//! so we read the stylus and touchscreen directly (user is in `input`).

use std::{sync::mpsc::Sender, thread};

use evdev::{AbsoluteAxisCode, AttributeSetRef, Device, EventSummary, KeyCode, PropType, SynchronizationCode};

#[derive(Debug)]
pub enum InputEvent {
    PenConnected,
    Pen {
        x: f32,
        y: f32,
        pressure: f32,
        touching: bool,
        in_range: bool,
        rubber: bool,
    },
    /// Normalized positions of all fingers currently on the glass, and whether any contact
    /// looks like a palm (flagged so by the touchscreen, or too big for a fingertip).
    Touch { at: std::time::SystemTime, contacts: Vec<(f32, f32)>, palm: bool },
    Error(String),
}

struct Axis {
    min: i32,
    range: f32,
}

impl Axis {
    fn of(device: &Device, code: AbsoluteAxisCode) -> Option<Axis> {
        let info = device
            .get_absinfo()
            .ok()?
            .find(|(axis, _)| *axis == code)?
            .1;
        Some(Axis {
            min: info.minimum(),
            range: (info.maximum() - info.minimum()).max(1) as f32,
        })
    }

    fn norm(&self, v: i32) -> f32 {
        ((v - self.min) as f32 / self.range).clamp(0.0, 1.0)
    }
}

pub fn spawn(sender: Sender<InputEvent>) {
    let pen_sender = sender.clone();
    thread::spawn(move || pen_loop(pen_sender));
    thread::spawn(move || touch_loop(sender));
}

fn pen_loop(sender: Sender<InputEvent>) {
    let Some((_, mut device)) = evdev::enumerate().find(|(_, d)| {
        d.supported_keys()
            .is_some_and(|k| k.contains(KeyCode::BTN_TOOL_PEN))
    }) else {
        let _ = sender.send(InputEvent::Error("no stylus found".into()));
        return;
    };
    let (Some(ax), Some(ay)) = (
        Axis::of(&device, AbsoluteAxisCode::ABS_X),
        Axis::of(&device, AbsoluteAxisCode::ABS_Y),
    ) else {
        let _ = sender.send(InputEvent::Error("stylus has no X/Y axes".into()));
        return;
    };
    let ap = Axis::of(&device, AbsoluteAxisCode::ABS_PRESSURE);
    let _ = sender.send(InputEvent::PenConnected);

    let (mut x, mut y, mut p) = (0, 0, 0);
    let (mut touching, mut pen, mut rubber) = (false, false, false);
    loop {
        let Ok(events) = device.fetch_events() else {
            let _ = sender.send(InputEvent::Error("stylus disconnected".into()));
            return;
        };
        for event in events {
            match event.destructure() {
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_X, v) => x = v,
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_Y, v) => y = v,
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_PRESSURE, v) => p = v,
                EventSummary::Key(_, KeyCode::BTN_TOUCH, v) => touching = v != 0,
                EventSummary::Key(_, KeyCode::BTN_TOOL_PEN, v) => pen = v != 0,
                EventSummary::Key(_, KeyCode::BTN_TOOL_RUBBER, v) => rubber = v != 0,
                EventSummary::Synchronization(_, SynchronizationCode::SYN_REPORT, _) => {
                    let pressure = match (&ap, touching) {
                        (Some(a), true) => a.norm(p).max(0.06),
                        (None, true) => 0.6,
                        _ => 0.0,
                    };
                    let frame = InputEvent::Pen {
                        x: ax.norm(x),
                        y: ay.norm(y),
                        pressure,
                        touching,
                        in_range: pen || rubber,
                        rubber,
                    };
                    if sender.send(frame).is_err() {
                        return;
                    }
                }
                _ => {}
            }
        }
    }
}

// Touchpads also report absolute multitouch positions. Only direct devices
// map those coordinates to the display, regardless of name or discovery order.
fn is_touchscreen(props: &AttributeSetRef<PropType>, axes: &AttributeSetRef<AbsoluteAxisCode>) -> bool {
    props.contains(PropType::DIRECT)
        && axes.contains(AbsoluteAxisCode::ABS_MT_POSITION_X)
        && axes.contains(AbsoluteAxisCode::ABS_MT_POSITION_Y)
}

fn touch_loop(sender: Sender<InputEvent>) {
    let Some((_, mut device)) = evdev::enumerate().find(|(_, d)| {
        d.supported_absolute_axes().is_some_and(|axes| is_touchscreen(d.properties(), axes))
    }) else {
        let _ = sender.send(InputEvent::Error("No accessible touchscreen found".into()));
        return;
    };
    if std::env::var_os("SKETCHPAD_DEBUG").is_some() {
        eprintln!("touchscreen: {:?}", device.name());
    }
    let (Some(ax), Some(ay)) = (
        Axis::of(&device, AbsoluteAxisCode::ABS_MT_POSITION_X),
        Axis::of(&device, AbsoluteAxisCode::ABS_MT_POSITION_Y),
    ) else {
        let _ = sender.send(InputEvent::Error("Cannot read touchscreen axes".into()));
        return;
    };

    // Contact size in device units per mm (the touchscreen says; 0 when it doesn't).
    let major_res = device
        .get_absinfo()
        .ok()
        .and_then(|mut a| a.find(|(axis, _)| *axis == AbsoluteAxisCode::ABS_MT_TOUCH_MAJOR))
        .map_or(0, |(_, info)| info.resolution());
    let debug = std::env::var_os("SKETCHPAD_DEBUG").is_some();

    const SLOTS: usize = 16;
    /// MT_TOOL_PALM: the touchscreen's own palm detection.
    const MT_TOOL_PALM: i32 = 2;
    /// Wider than this (mm) is not a fingertip.
    const PALM_MM: f32 = 20.0;
    let mut active = [false; SLOTS];
    let mut pos = [(0i32, 0i32); SLOTS];
    let mut tool = [0i32; SLOTS];
    let mut major = [0i32; SLOTS];
    let mut slot = 0usize;
    loop {
        let Ok(events) = device.fetch_events() else {
            let _ = sender.send(InputEvent::Error("Touchscreen disconnected".into()));
            return;
        };
        for event in events {
            match event.destructure() {
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_MT_SLOT, v) => {
                    slot = (v.max(0) as usize).min(SLOTS - 1)
                }
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_MT_TRACKING_ID, v) => {
                    active[slot] = v >= 0;
                    if v >= 0 {
                        tool[slot] = 0;
                        major[slot] = 0;
                    }
                }
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_MT_TOOL_TYPE, v) => tool[slot] = v,
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_MT_TOUCH_MAJOR, v) => major[slot] = v,
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_MT_POSITION_X, v) => {
                    pos[slot].0 = v
                }
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_MT_POSITION_Y, v) => {
                    pos[slot].1 = v
                }
                EventSummary::Synchronization(_, SynchronizationCode::SYN_REPORT, _) => {
                    let contacts = (0..SLOTS)
                        .filter(|&i| active[i])
                        .map(|i| (ax.norm(pos[i].0), ay.norm(pos[i].1)))
                        .collect();
                    let palm = (0..SLOTS).filter(|&i| active[i]).any(|i| {
                        tool[i] == MT_TOOL_PALM || (major_res > 0 && major[i] as f32 / major_res as f32 > PALM_MM)
                    });
                    if debug {
                        let sizes: Vec<String> = (0..SLOTS)
                            .filter(|&i| active[i])
                            .map(|i| format!("{:.1}mm/t{}", major[i] as f32 / major_res.max(1) as f32, tool[i]))
                            .collect();
                        if !sizes.is_empty() {
                            eprintln!("touch: {} palm={palm}", sizes.join(" "));
                        }
                    }
                    if sender.send(InputEvent::Touch { at: event.timestamp(), contacts, palm }).is_err() {
                        return;
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use evdev::AttributeSet;

    #[test]
    fn direct_screen_wins_over_multitouch_trackpads() {
        let mut axes = AttributeSet::new();
        axes.insert(AbsoluteAxisCode::ABS_MT_POSITION_X);
        axes.insert(AbsoluteAxisCode::ABS_MT_POSITION_Y);
        let mut pad = AttributeSet::new();
        pad.insert(PropType::POINTER);
        pad.insert(PropType::BUTTONPAD);
        let mut screen = AttributeSet::new();
        screen.insert(PropType::DIRECT);
        assert!(!is_touchscreen(&pad, &axes));
        assert!(is_touchscreen(&screen, &axes));
        assert!(!is_touchscreen(&screen, &AttributeSet::new()));
    }
}

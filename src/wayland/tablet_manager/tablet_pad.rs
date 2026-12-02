use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use wayland_protocols::wp::tablet::zv2::server::{
    zwp_tablet_pad_group_v2::{self, ZwpTabletPadGroupV2},
    zwp_tablet_pad_ring_v2::{self, ZwpTabletPadRingV2},
    zwp_tablet_pad_strip_v2::{self, ZwpTabletPadStripV2},
    zwp_tablet_pad_v2::{self, ZwpTabletPadV2},
    zwp_tablet_seat_v2::ZwpTabletSeatV2,
};
use wayland_server::{
    backend::ClientId, protocol::wl_surface::WlSurface, Client, DataInit, Dispatch, DisplayHandle, Resource,
};

use crate::utils::SERIAL_COUNTER;

use super::{tablet::TabletHandle, TabletManagerState};

/// Description of a tablet pad device (the buttons, rings and strips of a
/// graphics tablet, separate from its tools)
#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub struct TabletPadDescriptor {
    /// Pad device name
    pub name: String,
    /// Path to the device
    pub syspath: Option<PathBuf>,
    /// Number of buttons on the pad
    pub buttons: u32,
    /// Mode groups of the pad (at least one)
    pub groups: Vec<TabletPadGroupDescriptor>,
}

/// One mode group of a tablet pad: the buttons, rings and strips that
/// share a mode
#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub struct TabletPadGroupDescriptor {
    /// Indices of the pad buttons in this group
    pub buttons: Vec<u32>,
    /// Number of rings in this group
    pub rings: u32,
    /// Number of strips in this group
    pub strips: u32,
    /// Number of modes the group can switch between (0 or 1: none)
    pub modes: u32,
}

#[derive(Debug)]
struct PadInstance {
    pad: ZwpTabletPadV2,
    groups: Vec<GroupInstance>,
}

#[derive(Debug)]
struct GroupInstance {
    group: ZwpTabletPadGroupV2,
    rings: Vec<ZwpTabletPadRingV2>,
    strips: Vec<ZwpTabletPadStripV2>,
}

#[derive(Debug, Default)]
struct TabletPad {
    instances: Vec<PadInstance>,
    focus: Option<WlSurface>,
}

/// Handle to a tablet pad device
///
/// Events go to the pad object of the client owning the focused surface
/// (see [`TabletPadHandle::enter`]).
#[derive(Debug, Default, Clone)]
pub struct TabletPadHandle {
    inner: Arc<Mutex<TabletPad>>,
}

/// Source of a ring or strip event
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabletPadAxisSource {
    /// A finger on the ring or strip
    Finger,
    /// Another or an unknown source
    Unknown,
}

impl TabletPadHandle {
    pub(super) fn new_instance<D>(
        &self,
        client: &Client,
        dh: &DisplayHandle,
        seat: &ZwpTabletSeatV2,
        desc: &TabletPadDescriptor,
    ) where
        D: Dispatch<ZwpTabletPadV2, TabletPadUserData>,
        D: Dispatch<ZwpTabletPadGroupV2, TabletPadGroupUserData>,
        D: Dispatch<ZwpTabletPadRingV2, TabletPadRingUserData>,
        D: Dispatch<ZwpTabletPadStripV2, TabletPadStripUserData>,
        D: 'static,
    {
        let Ok(pad) = client.create_resource::<ZwpTabletPadV2, _, D>(
            dh,
            seat.version(),
            TabletPadUserData { handle: self.clone() },
        ) else {
            return;
        };
        seat.pad_added(&pad);
        if let Some(path) = desc.syspath.as_ref().and_then(|p| p.to_str()) {
            pad.path(path.to_owned());
        }
        pad.buttons(desc.buttons);

        let mut groups = Vec::new();
        for group_desc in &desc.groups {
            let Ok(group) = client.create_resource::<ZwpTabletPadGroupV2, _, D>(
                dh,
                pad.version(),
                TabletPadGroupUserData {},
            ) else {
                continue;
            };
            pad.group(&group);
            let buttons: Vec<u8> = group_desc.buttons.iter().flat_map(|b| b.to_ne_bytes()).collect();
            group.buttons(buttons);
            let mut rings = Vec::new();
            for _ in 0..group_desc.rings {
                if let Ok(ring) = client.create_resource::<ZwpTabletPadRingV2, _, D>(
                    dh,
                    group.version(),
                    TabletPadRingUserData {},
                ) {
                    group.ring(&ring);
                    rings.push(ring);
                }
            }
            let mut strips = Vec::new();
            for _ in 0..group_desc.strips {
                if let Ok(strip) = client.create_resource::<ZwpTabletPadStripV2, _, D>(
                    dh,
                    group.version(),
                    TabletPadStripUserData {},
                ) {
                    group.strip(&strip);
                    strips.push(strip);
                }
            }
            group.modes(group_desc.modes);
            group.done();
            groups.push(GroupInstance { group, rings, strips });
        }
        pad.done();

        self.inner
            .lock()
            .unwrap()
            .instances
            .push(PadInstance { pad, groups });
    }

    fn with_focused<F>(&self, cb: F)
    where
        F: FnOnce(&PadInstance),
    {
        let inner = self.inner.lock().unwrap();
        let Some(focus) = inner.focus.as_ref() else {
            return;
        };
        if let Some(instance) = inner
            .instances
            .iter()
            .find(|i| i.pad.id().same_client_as(&focus.id()))
        {
            cb(instance);
        }
    }

    /// The pad's focus moves to `surface`, an input of `tablet` (the pad's
    /// events then go to that surface's client).
    ///
    /// Leaves the previous surface first. Nothing is sent if the client
    /// has no object for the pad or the tablet.
    pub fn enter(&self, surface: &WlSurface, tablet: &TabletHandle) {
        if self.inner.lock().unwrap().focus.as_ref() == Some(surface) {
            return;
        }
        self.leave();
        self.inner.lock().unwrap().focus = Some(surface.clone());
        self.with_focused(|instance| {
            tablet.with_focused_tablet(surface, |wl_tablet| {
                instance
                    .pad
                    .enter(SERIAL_COUNTER.next_serial().into(), wl_tablet, surface);
            });
        });
    }

    /// The pad loses its focus.
    pub fn leave(&self) {
        let focus = self.inner.lock().unwrap().focus.clone();
        let Some(focus) = focus else {
            return;
        };
        if focus.is_alive() {
            self.with_focused(|instance| {
                instance.pad.leave(SERIAL_COUNTER.next_serial().into(), &focus);
            });
        }
        self.inner.lock().unwrap().focus = None;
    }

    /// A pad button was pressed or released.
    pub fn button(&self, button: u32, pressed: bool, time: u32) {
        let state = if pressed {
            zwp_tablet_pad_v2::ButtonState::Pressed
        } else {
            zwp_tablet_pad_v2::ButtonState::Released
        };
        self.with_focused(|instance| instance.pad.button(time, button, state));
    }

    /// A ring moved to `angle` degrees (clockwise from the top), or the
    /// interaction stopped (`None`).
    pub fn ring(
        &self,
        group: usize,
        ring: usize,
        angle: Option<f64>,
        source: TabletPadAxisSource,
        time: u32,
    ) {
        self.with_focused(|instance| {
            let Some(ring) = instance.groups.get(group).and_then(|g| g.rings.get(ring)) else {
                return;
            };
            if source == TabletPadAxisSource::Finger {
                ring.source(zwp_tablet_pad_ring_v2::Source::Finger);
            }
            match angle {
                Some(angle) => ring.angle(angle),
                None => ring.stop(),
            }
            ring.frame(time);
        });
    }

    /// A strip moved to `position` (0 to 65535, top/left to bottom/right),
    /// or the interaction stopped (`None`).
    pub fn strip(
        &self,
        group: usize,
        strip: usize,
        position: Option<u32>,
        source: TabletPadAxisSource,
        time: u32,
    ) {
        self.with_focused(|instance| {
            let Some(strip) = instance.groups.get(group).and_then(|g| g.strips.get(strip)) else {
                return;
            };
            if source == TabletPadAxisSource::Finger {
                strip.source(zwp_tablet_pad_strip_v2::Source::Finger);
            }
            match position {
                Some(position) => strip.position(position.min(65535)),
                None => strip.stop(),
            }
            strip.frame(time);
        });
    }

    /// A mode group switched to `mode`.
    pub fn mode_switch(&self, group: usize, mode: u32, time: u32) {
        self.with_focused(|instance| {
            if let Some(g) = instance.groups.get(group) {
                g.group
                    .mode_switch(time, SERIAL_COUNTER.next_serial().into(), mode);
            }
        });
    }

    /// The pad was unplugged: clients are told and drop their objects.
    pub(super) fn removed(&self) {
        let mut inner = self.inner.lock().unwrap();
        for instance in inner.instances.drain(..) {
            instance.pad.removed();
        }
        inner.focus = None;
    }
}

/// User data of ZwpTabletPadV2 object
#[derive(Debug)]
pub struct TabletPadUserData {
    handle: TabletPadHandle,
}

/// User data of ZwpTabletPadGroupV2 object
#[derive(Debug)]
pub struct TabletPadGroupUserData {}

/// User data of ZwpTabletPadRingV2 object
#[derive(Debug)]
pub struct TabletPadRingUserData {}

/// User data of ZwpTabletPadStripV2 object
#[derive(Debug)]
pub struct TabletPadStripUserData {}

impl<D> Dispatch<ZwpTabletPadV2, TabletPadUserData, D> for TabletManagerState
where
    D: Dispatch<ZwpTabletPadV2, TabletPadUserData>,
    D: 'static,
{
    fn request(
        _state: &mut D,
        _client: &Client,
        _pad: &ZwpTabletPadV2,
        _request: zwp_tablet_pad_v2::Request,
        _data: &TabletPadUserData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        // set_feedback is a hint for on-screen displays; destroy is handled
        // in `destroyed`.
    }

    fn destroyed(_state: &mut D, _client: ClientId, pad: &ZwpTabletPadV2, data: &TabletPadUserData) {
        data.handle
            .inner
            .lock()
            .unwrap()
            .instances
            .retain(|i| i.pad.id() != pad.id());
    }
}

impl<D> Dispatch<ZwpTabletPadGroupV2, TabletPadGroupUserData, D> for TabletManagerState
where
    D: Dispatch<ZwpTabletPadGroupV2, TabletPadGroupUserData>,
    D: 'static,
{
    fn request(
        _state: &mut D,
        _client: &Client,
        _group: &ZwpTabletPadGroupV2,
        _request: zwp_tablet_pad_group_v2::Request,
        _data: &TabletPadGroupUserData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
    }
}

impl<D> Dispatch<ZwpTabletPadRingV2, TabletPadRingUserData, D> for TabletManagerState
where
    D: Dispatch<ZwpTabletPadRingV2, TabletPadRingUserData>,
    D: 'static,
{
    fn request(
        _state: &mut D,
        _client: &Client,
        _ring: &ZwpTabletPadRingV2,
        _request: zwp_tablet_pad_ring_v2::Request,
        _data: &TabletPadRingUserData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
    }
}

impl<D> Dispatch<ZwpTabletPadStripV2, TabletPadStripUserData, D> for TabletManagerState
where
    D: Dispatch<ZwpTabletPadStripV2, TabletPadStripUserData>,
    D: 'static,
{
    fn request(
        _state: &mut D,
        _client: &Client,
        _strip: &ZwpTabletPadStripV2,
        _request: zwp_tablet_pad_strip_v2::Request,
        _data: &TabletPadStripUserData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
    }
}

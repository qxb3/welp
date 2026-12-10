//! Wayland protocol dispatch for the daemon: registry/output/layer-surface
//! callbacks. Split out of `mod.rs` (which owns the daemon state and the
//! event loop) — as a submodule it can still see the daemon's private fields.

use super::*;

impl Dispatch<WlRegistry, GlobalListContents> for Daemon {
    fn event(
        state: &mut Self,
        _registry: &WlRegistry,
        event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global { name, interface, version }
                if interface == "wl_output" =>
            {
                state.create_output(name, version);
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.remove_output_by_registry_name(name);
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, OutputId> for Daemon {
    fn event(
        state: &mut Self,
        _proxy: &WlOutput,
        event: wl_output::Event,
        data: &OutputId,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let Some(pos) = state.position_of(data.0) else { return };
        let out = &mut state.outputs[pos];
        match event {
            wl_output::Event::Geometry { x, y, .. } => out.position = (x, y),
            wl_output::Event::Mode { flags, width, height, refresh } => {
                match flags {
                    WEnum::Value(mode) if mode.contains(wl_output::Mode::Current) => {
                        out.mode = (width as u32, height as u32);
                        if refresh > 0 {
                            // Mode refresh is in millihertz.
                            out.refresh_hz = ((refresh + 500) / 1000) as u32;
                        }
                    }
                    _ => {}
                }
            }
            wl_output::Event::Scale { factor } if factor > 0 && factor != out.scale => {
                out.scale = factor;
                out.surface.set_buffer_scale(factor);
                // Buffer geometry changed: the painter must rebuild its buffers.
                let (id, surface, size, configured) =
                    (out.id, out.surface.clone(), out.size, out.configured);
                if configured {
                    let scale = out.scale;
                    let qh = state.qh.clone();
                    if let Err(e) = state.painter.ensure(id, &surface, size, scale, &qh) {
                        eprintln!("welp: cannot resize output {id}: {e}");
                    }
                    state.outputs[pos].needs_paint = true;
                }
            }
            wl_output::Event::Name { name } => out.name = name,
            wl_output::Event::Description { description } => out.description = description,
            wl_output::Event::Done => {
                state.recompute_desktop();
                // Monitor arrangement changes arrive here; re-ask the compositor,
                // debounced, so moving a screen does not need a daemon restart.
                state.refresh_compositor_layout(false);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, OutputId> for Daemon {
    fn event(
        state: &mut Self,
        proxy: &ZwlrLayerSurfaceV1,
        event: LayerEvent,
        data: &OutputId,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            LayerEvent::Configure { serial, width, height } => {
                proxy.ack_configure(serial);
                let Some(pos) = state.position_of(data.0) else { return };
                let (scale, mode, id, surface, label) = {
                    let out = &state.outputs[pos];
                    (out.scale, out.mode, out.id, out.surface.clone(), out.label())
                };
                let scale_u = scale.max(1) as u32;
                let fallback = if mode.0 > 0 && mode.1 > 0 {
                    (mode.0 / scale_u, mode.1 / scale_u)
                } else {
                    (1920, 1080)
                };
                let size = if width > 0 && height > 0 { (width, height) } else { fallback };
                {
                    let out = &mut state.outputs[pos];
                    out.size = size;
                    out.configured = true;
                    out.needs_paint = true;
                }
                if let Err(e) = state.painter.ensure(id, &surface, size, scale, qh) {
                    eprintln!("welp: cannot attach renderer to output {label}: {e}");
                    return;
                }
                if !state.compositor_layout.contains_key(&label) {
                    state.refresh_compositor_layout(true);
                }
                state.recompute_desktop();
                state.log(&format!("output {label} configured {}x{} (scale {scale})", size.0, size.1));
                // No direct paint here: needs_paint is set above and tick()
                // paints right after dispatch. Painting from Configure too
                // double-presented every frame on compositors that send
                // configure events per commit cycle.
            }
            LayerEvent::Closed => {
                state.remove_output(data.0);
            }
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, OutputId> for Daemon {
    fn event(
        state: &mut Self,
        _proxy: &WlCallback,
        event: wayland_client::protocol::wl_callback::Event,
        data: &OutputId,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_callback::Event::Done { .. } = event {
            let Some(pos) = state.position_of(data.0) else { return };
            state.outputs[pos].callback_since = None;
            if state.transition.is_some() {
                state.paint_output(pos);
            }
        }
    }
}

impl Dispatch<ZwlrOutputManagerV1, ()> for Daemon {
    fn event(
        state: &mut Self,
        _proxy: &ZwlrOutputManagerV1,
        event: ManagerEvent,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ManagerEvent::Head { head } => {
                state.heads.entry(head.id()).or_insert(HeadState {
                    name: String::new(),
                    position: (0, 0),
                    enabled: true,
                });
            }
            ManagerEvent::Done { .. } => {
                state.recompute_desktop();
                for out in &mut state.outputs {
                    out.needs_paint = true;
                }
                state.paint_dirty();
            }
            ManagerEvent::Finished => {
                state.heads.clear();
                state.output_manager = None;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(Daemon, ZwlrOutputManagerV1, [
        zwlr_output_manager_v1::EVT_HEAD_OPCODE => (ZwlrOutputHeadV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputHeadV1, ()> for Daemon {
    fn event(
        state: &mut Self,
        proxy: &ZwlrOutputHeadV1,
        event: HeadEvent,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let key = proxy.id();
        match event {
            HeadEvent::Name { name } => {
                if let Some(head) = state.heads.get_mut(&key) {
                    head.name = name;
                }
            }
            HeadEvent::Position { x, y } => {
                if let Some(head) = state.heads.get_mut(&key) {
                    head.position = (x, y);
                }
            }
            HeadEvent::Enabled { enabled } => {
                if let Some(head) = state.heads.get_mut(&key) {
                    head.enabled = enabled != 0;
                }
            }
            HeadEvent::Finished => {
                state.heads.remove(&key);
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(Daemon, ZwlrOutputHeadV1, [
        zwlr_output_head_v1::EVT_MODE_OPCODE => (ZwlrOutputModeV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputModeV1, ()> for Daemon {
    fn event(
        _state: &mut Self,
        _proxy: &ZwlrOutputModeV1,
        _event: <ZwlrOutputModeV1 as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlCompositor, ()> for Daemon {
    fn event(
        _state: &mut Self,
        _proxy: &WlCompositor,
        _event: <WlCompositor as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSurface, ()> for Daemon {
    fn event(
        _state: &mut Self,
        _proxy: &WlSurface,
        _event: <WlSurface as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrLayerShellV1, ()> for Daemon {
    fn event(
        _state: &mut Self,
        _proxy: &ZwlrLayerShellV1,
        _event: <ZwlrLayerShellV1 as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlShm, ()> for Daemon {
    fn event(
        _state: &mut Self,
        _proxy: &WlShm,
        _event: <WlShm as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlShmPool, ()> for Daemon {
    fn event(
        _state: &mut Self,
        _proxy: &WlShmPool,
        _event: <WlShmPool as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlBuffer, ()> for Daemon {
    fn event(
        _state: &mut Self,
        _proxy: &WlBuffer,
        _event: <WlBuffer as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

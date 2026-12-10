//! Outputs and layout: hotplug create/remove, desktop bounding box,
//! compositor layout refresh and per-output geometry. Split out of
//! `mod.rs` — as a submodule it can still see private fields.

use super::*;

impl Daemon {
    pub(super) fn create_output(&mut self, registry_name: u32, version: u32) {
        let id = self.next_output_id;
        self.next_output_id += 1;

        let wl_output: WlOutput = self.registry.bind(
            registry_name,
            version.min(4),
            &self.qh,
            OutputId(id),
        );
        let surface = self.compositor.create_surface(&self.qh, ());
        surface.set_buffer_scale(1);

        let layer = self.layer_shell.get_layer_surface(
            &surface,
            Some(&wl_output),
            Layer::Background,
            "welp".to_string(),
            &self.qh,
            OutputId(id),
        );
        layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        // -1: cover the whole output instead of the area left over by bars/panels.
        // A wallpaper must not be inset by another layer's exclusive zone.
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        // Size (0,0) with all edges anchored asks the compositor for the full output.
        layer.set_size(0, 0);
        surface.commit();

        self.outputs.push(Output {
            id,
            registry_name,
            wl_output,
            name: String::new(),
            description: String::new(),
            position: (0, 0),
            scale: 1,
            mode: (0, 0),
            refresh_hz: 0,
            size: (0, 0),
            configured: false,
            surface,
            layer: Some(layer),
            displayed: self.wallpaper.clone(),
            pending: None,
            callback_since: None,
            needs_paint: false,
            last_dump_bucket: -1,
            anim_due: HashMap::new(),
            presented_seq: HashMap::new(),
            transition_due: Instant::now(),
        });
        self.log(&format!("output {id} added (registry {registry_name})"));
    }

    pub(super) fn position_of(&self, id: usize) -> Option<usize> {
        self.outputs.iter().position(|o| o.id == id)
    }

    pub(super) fn remove_output(&mut self, id: usize) {
        let Some(pos) = self.position_of(id) else { return };
        let mut out = self.outputs.remove(pos);
        let label = out.label();
        self.painter.forget(id);
        if let Some(layer) = out.layer.take() {
            layer.destroy();
        }
        out.surface.destroy();
        self.recompute_desktop();
        for o in &mut self.outputs {
            o.needs_paint = true;
        }
        self.log(&format!("output {label} removed"));
    }

    pub(super) fn remove_output_by_registry_name(&mut self, registry_name: u32) {
        if let Some(out) = self.outputs.iter().find(|o| o.registry_name == registry_name) {
            let id = out.id;
            self.remove_output(id);
            self.refresh_compositor_layout(false);
        }
    }

    pub(super) fn recompute_desktop(&mut self) {
        self.layout_pos.clear();
        let configured: Vec<usize> = (0..self.outputs.len())
            .filter(|i| self.outputs[*i].configured)
            .collect();
        if configured.is_empty() {
            self.desktop_origin = (0, 0);
            self.desktop = (1920.0, 1080.0);
            return;
        }

        // Position priority: the compositor's own answer (hyprctl/swaymsg/niri), then
        // wlr-output-management heads, then wl_output.geometry, which lies often.
        let mut positions: Vec<(usize, (i32, i32))> = Vec::with_capacity(configured.len());
        let mut from_compositor = false;
        let mut from_heads = false;
        for &i in &configured {
            let out = &self.outputs[i];
            let label = out.label();
            let pos = if let Some(pos) = self.compositor_layout.get(&label).copied() {
                from_compositor = true;
                pos
            } else if let Some(head) = self
                .heads
                .values()
                .find(|h| !h.name.is_empty() && h.name == label)
            {
                from_heads = true;
                head.position
            } else {
                out.position
            };
            positions.push((i, pos));
        }

        // If the compositor exposes no layout at all every head sits at 0,0; lay those
        // out left-to-right so desktop-space shaders still get a sane bounding box.
        let mut seen = std::collections::HashSet::new();
        let duplicated = positions.len() > 1 && positions.iter().any(|(_, p)| !seen.insert(*p));
        if duplicated {
            let mut x = 0;
            for (i, pos) in positions.iter_mut() {
                *pos = (x, 0);
                x += self.outputs[*i].size.0 as i32;
            }
        }

        let mut min = (i32::MAX, i32::MAX);
        let mut max = (i32::MIN, i32::MIN);
        for (i, (x, y)) in positions {
            let out = &self.outputs[i];
            let (w, h) = (out.size.0 as i32, out.size.1 as i32);
            self.layout_pos.insert(out.id, (x, y));
            min.0 = min.0.min(x);
            min.1 = min.1.min(y);
            max.0 = max.0.max(x + w);
            max.1 = max.1.max(y + h);
        }

        self.desktop_origin = min;
        self.desktop = (
            (max.0 - min.0).max(1) as f32,
            (max.1 - min.1).max(1) as f32,
        );
        // Keep centre/corner origins glued to the desktop as it changes. Random and
        // cursor are resolved per transition, in `refresh_origin`.
        if !matches!(self.origin, OriginSpec::Random | OriginSpec::Cursor) {
            self.origin_px = self.origin.resolve(self.desktop, None, 1);
        }

        self.layout_source = if duplicated {
            "assumed left-to-right".to_string()
        } else if from_compositor {
            self.session.name().to_string()
        } else if from_heads {
            "wlr-output-management".to_string()
        } else {
            "wl_output geometry".to_string()
        };
    }

    /// Ask the compositor where its monitors are. Runs at startup and on output
    /// changes only, debounced so a burst of output events costs one subprocess.
    pub(super) fn refresh_compositor_layout(&mut self, force: bool) {
        if self.session == Compositor::Unknown {
            return;
        }
        if !force {
            if let Some(last) = self.last_layout_query {
                if last.elapsed() < Duration::from_millis(500) {
                    return;
                }
            }
        }
        self.last_layout_query = Some(Instant::now());

        let heads = match self.session.query() {
            Ok(heads) => heads,
            Err(e) => {
                self.log(&format!(
                    "cannot read layout from {}: {e}",
                    self.session.name()
                ));
                return;
            }
        };

        let mut changed = false;
        let mut known = Vec::with_capacity(heads.len());
        for HeadPos { name, x, y } in heads {
            if self.compositor_layout.insert(name.clone(), (x, y)) != Some((x, y)) {
                changed = true;
            }
            known.push(name);
        }
        let before = self.compositor_layout.len();
        self.compositor_layout.retain(|name, _| known.contains(name));
        if self.compositor_layout.len() != before {
            changed = true;
        }

        self.log(&format!(
            "layout from {}: {:?}",
            self.session.name(),
            self.compositor_layout
        ));

        if changed {
            self.recompute_desktop();
            for out in &mut self.outputs {
                out.needs_paint = true;
            }
            self.paint_dirty();
        }
    }

    pub(super) fn geom_for(&self, out: &Output) -> OutputGeom {
        let pos = self.layout_pos.get(&out.id).copied().unwrap_or(out.position);
        OutputGeom {
            origin: (
                (pos.0 - self.desktop_origin.0) as f32,
                (pos.1 - self.desktop_origin.1) as f32,
            ),
            size: (out.size.0 as f32, out.size.1 as f32),
            scale: out.scale,
        }
    }
}

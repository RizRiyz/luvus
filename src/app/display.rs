use super::*;

#[derive(Clone, Copy)]
pub(super) struct RenderDisplay {
    graphics_ready: bool,
    cell_width_px: u16,
    cell_height_px: u16,
}

impl App {
    pub(crate) fn set_client_cell_pixels(&mut self, width: u16, height: u16) {
        self.cell_width_px = width;
        self.cell_height_px = height;
        // In-flight workers and running engines share this current pair. No
        // engine lock or passive rendering projection participates in updates.
        self.runtime_cells.set(width, height);
    }

    /// Use one client's display for its frame only. Child graphics queries and
    /// the cell size shared with workers stay on the foreground display.
    pub(crate) fn set_render_display(&mut self, ready: bool, width: u16, height: u16) {
        self.render_display = Some(RenderDisplay {
            graphics_ready: ready,
            cell_width_px: width,
            cell_height_px: height,
        });
    }

    pub(crate) fn clear_render_display(&mut self) {
        self.render_display = None;
    }

    pub(crate) fn shown_graphics_ready(&self) -> bool {
        self.render_display
            .map(|display| display.graphics_ready)
            .unwrap_or(self.host_graphics_ready)
    }

    pub(crate) fn shown_cell_pixels(&self) -> (u16, u16) {
        self.render_display
            .map(|display| (display.cell_width_px, display.cell_height_px))
            .unwrap_or((self.cell_width_px, self.cell_height_px))
    }

    pub(crate) fn set_host_graphics_ready(&mut self, ready: bool) {
        self.host_graphics_ready = ready;
        self.refresh_host_draw();
    }

    pub(crate) fn refresh_host_draw(&self) {
        self.kitty_pipeline.set(self.config.kitty_graphics);
        self.host_draw.store(
            self.host_graphics_ready && self.config.kitty_graphics,
            std::sync::atomic::Ordering::Release,
        );
    }

    pub(super) fn painted_cell_aspect(&self) -> f32 {
        if self.cell_width_px > 0 && self.cell_height_px > 0 {
            f32::from(self.cell_height_px) / f32::from(self.cell_width_px)
        } else {
            crate::layout::CELL_ASPECT_HEIGHT_OVER_WIDTH
        }
    }
}

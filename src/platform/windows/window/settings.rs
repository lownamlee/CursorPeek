use std::time::Duration;

use crate::{
    preview::PreviewSize,
    settings::{SettingsDocument, Theme},
};

use super::super::TrayMenuState;
use super::MessageWindow;

impl MessageWindow {
    pub(super) fn tray_menu_state(&self) -> TrayMenuState {
        let settings = self
            .settings_document
            .as_ref()
            .expect("a live tray requires the application settings")
            .settings();
        TrayMenuState {
            paused: self.paused,
            dwell_delay_ms: settings.dwell_delay_ms(),
            preview_width: settings.preview_width(),
            preview_height: settings.preview_height(),
            theme: settings.theme(),
            start_with_windows: settings.start_with_windows(),
            video_previews: settings.video_previews(),
            video_audio: settings.video_audio(),
        }
    }

    pub(super) fn update_dwell_delay(&mut self, dwell_delay_ms: u64) {
        let mut updated = self
            .settings_document
            .as_ref()
            .expect("a settings command requires the loaded document")
            .clone();
        if let Err(error) = updated.set_dwell_delay_ms(dwell_delay_ms) {
            self.show_settings_error("The dwell delay was not changed.", &error.to_string());
            return;
        }
        if !self.save_settings(&updated) {
            return;
        }

        self.settings_document = Some(updated);
        self.cancel_dwell();
        self.hover_state
            .set_delay(Duration::from_millis(dwell_delay_ms));
    }

    pub(super) fn update_preview_size(&mut self, width: u16, height: u16) {
        let mut updated = self
            .settings_document
            .as_ref()
            .expect("a settings command requires the loaded document")
            .clone();
        if let Err(error) = updated.set_preview_size(width, height) {
            self.show_settings_error("The preview size was not changed.", &error.to_string());
            return;
        }
        if !self.save_settings(&updated) {
            return;
        }

        self.settings_document = Some(updated);
        self.cancel_dwell();
        self.preview_size = PreviewSize::new(u32::from(width), u32::from(height));
    }

    pub(super) fn update_theme(&mut self, theme: Theme) {
        let mut updated = self
            .settings_document
            .as_ref()
            .expect("a settings command requires the loaded document")
            .clone();
        updated.set_theme(theme);
        if !self.save_settings(&updated) {
            return;
        }

        self.settings_document = Some(updated);
        self.cancel_dwell();
        if let Some(preview) = self.preview_window.as_ref()
            && let Err(error) = preview.set_theme(theme)
        {
            drop(self.preview_window.take());
            self.show_settings_error(
                "The theme was saved, but the preview could not be refreshed.",
                &error.to_string(),
            );
        }
    }

    pub(super) fn toggle_start_with_windows(&mut self) {
        let current = self
            .settings_document
            .as_ref()
            .expect("a settings command requires the loaded document")
            .settings()
            .start_with_windows();
        let desired = !current;
        let registration = self
            .startup_registration
            .as_ref()
            .expect("a startup command requires the current executable registration");

        if let Err(error) = registration.set_enabled(desired) {
            self.show_settings_error(
                "The Start with Windows setting was not changed.",
                &error.to_string(),
            );
            return;
        }

        let mut updated = self
            .settings_document
            .as_ref()
            .expect("a settings command requires the loaded document")
            .clone();
        updated.set_start_with_windows(desired);
        let save_result = self
            .settings_file
            .as_ref()
            .expect("a settings command requires the discovered settings file")
            .save(&updated);
        if let Err(error) = save_result {
            let rollback = registration.set_enabled(current);
            let detail = match rollback {
                Ok(()) => error.to_string(),
                Err(rollback_error) => format!(
                    "{error}\r\n\r\nThe startup registration could not be rolled back: \
                     {rollback_error}"
                ),
            };
            self.show_settings_error("The Start with Windows setting was not saved.", &detail);
            return;
        }

        self.settings_document = Some(updated);
    }

    pub(super) fn toggle_video_previews(&mut self) {
        let mut updated = self
            .settings_document
            .as_ref()
            .expect("a settings command requires the loaded document")
            .clone();
        let enabled = !updated.settings().video_previews();
        updated.set_video_previews(enabled);
        if self.save_settings(&updated) {
            self.settings_document = Some(updated);
            self.cancel_dwell();
        }
    }

    pub(super) fn toggle_video_audio(&mut self) {
        let mut updated = self
            .settings_document
            .as_ref()
            .expect("a settings command requires the loaded document")
            .clone();
        let enabled = !updated.settings().video_audio();
        updated.set_video_audio(enabled);
        if self.save_settings(&updated) {
            self.settings_document = Some(updated);
            self.cancel_dwell();
        }
    }

    fn save_settings(&self, updated: &SettingsDocument) -> bool {
        match self
            .settings_file
            .as_ref()
            .expect("a settings command requires the discovered settings file")
            .save(updated)
        {
            Ok(()) => true,
            Err(error) => {
                self.show_settings_error("The settings file was not updated.", &error.to_string());
                false
            }
        }
    }

    fn show_settings_error(&self, summary: &str, detail: &str) {
        self.tray_icon
            .as_ref()
            .expect("a settings command requires the live tray owner")
            .show_error(&format!("{summary}\r\n\r\n{detail}"));
    }
}

use super::*;
use crate::karaoke::KaraokeStatus;

/// Plain state and transition logic for Now Playing karaoke controls,
/// kept independent of GPUI so it can be unit tested directly.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct KaraokeUi {
    pub enabled: bool,
    pub vocal_gain: f32,
    pub status: KaraokeStatus,
}

impl KaraokeUi {
    pub(crate) fn sync_preferences(&mut self, prefs: &Preferences) {
        self.enabled = prefs.karaoke;
        self.vocal_gain = prefs.karaoke_vocal_gain.clamp(0.0, 1.0);
        if !self.enabled {
            self.status = KaraokeStatus::Off;
        }
    }

    pub(crate) fn toggle(&mut self, prefs: &mut Preferences) -> bool {
        let next = !prefs.karaoke;
        prefs.karaoke = next;
        self.enabled = next;
        if !next {
            self.status = KaraokeStatus::Off;
        } else if matches!(
            self.status,
            KaraokeStatus::Off | KaraokeStatus::Unavailable(_)
        ) {
            self.status = KaraokeStatus::Preparing;
        }
        next
    }

    pub(crate) fn set_vocal_gain(&mut self, gain: f32, prefs: &mut Preferences) {
        let clamped = gain.clamp(0.0, 1.0);
        prefs.karaoke_vocal_gain = clamped;
        self.vocal_gain = clamped;
    }

    pub(crate) fn on_status(&mut self, status: KaraokeStatus) {
        if !self.enabled && status != KaraokeStatus::Off {
            return;
        }
        self.status = status;
    }

    pub(crate) fn retry(&mut self) -> bool {
        if !self.enabled || !matches!(self.status, KaraokeStatus::Unavailable(_)) {
            return false;
        }
        self.status = KaraokeStatus::Preparing;
        true
    }

    pub(crate) fn retry_visible(&self) -> bool {
        self.enabled && matches!(self.status, KaraokeStatus::Unavailable(_))
    }

    pub(crate) fn slider_visible(&self) -> bool {
        self.enabled
    }

    pub(crate) fn vocal_level_label(&self) -> String {
        format!(
            "Vocals {}%",
            (self.vocal_gain.clamp(0.0, 1.0) * 100.0).round() as u32
        )
    }

    pub(crate) fn status_label(&self) -> Option<String> {
        match &self.status {
            KaraokeStatus::Off => None,
            KaraokeStatus::Downloading { downloaded, total } => Some(match total {
                Some(total) if *total > 0 => {
                    let pct = ((*downloaded as f64 / *total as f64) * 100.0)
                        .clamp(0.0, 100.0)
                        .round() as u32;
                    format!("Downloading karaoke model ({pct}%)…")
                }
                _ => "Downloading karaoke model…".into(),
            }),
            KaraokeStatus::Preparing => Some("Preparing karaoke…".into()),
            KaraokeStatus::Active => Some("Karaoke active".into()),
            KaraokeStatus::Paused => Some("Karaoke paused — device too slow".into()),
            KaraokeStatus::Unavailable(reason) => Some(format!("Karaoke unavailable: {reason}")),
        }
    }
}

impl MusicApp {
    pub(super) fn toggle_karaoke(&mut self, cx: &mut Context<Self>) {
        self.karaoke.toggle(&mut self.preferences);
        self.save_preferences();
        cx.notify();
    }

    pub(super) fn preview_karaoke_vocal_gain(&mut self, gain: f32, cx: &mut Context<Self>) {
        if (self.preferences.karaoke_vocal_gain - gain).abs() < 0.005 {
            return;
        }
        self.karaoke.set_vocal_gain(gain, &mut self.preferences);
        self.service.player.send(PlayerCommand::KaraokeVocalGain(
            self.preferences.karaoke_vocal_gain,
        ));
        cx.notify();
    }

    pub(super) fn commit_karaoke_vocal_gain(&mut self, gain: f32, cx: &mut Context<Self>) {
        self.karaoke.set_vocal_gain(gain, &mut self.preferences);
        self.save_preferences();
        cx.notify();
    }

    pub(super) fn retry_karaoke(&mut self, cx: &mut Context<Self>) {
        if self.karaoke.retry() {
            self.service.send(Command::RetryKaraoke);
            cx.notify();
        }
    }

    /// Karaoke toggle, vocal-level slider, and status indicator for Now Playing.
    pub(super) fn karaoke_controls(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let colors = ink(cx);
        let remote = self.device_status.remote_id().is_some();
        let enabled = self.karaoke.enabled;
        let status_label = self.karaoke.status_label();
        let vocal_label = self.karaoke.vocal_level_label();

        let toggle = div()
            .id("karaoke-toggle")
            .test_support()
            .role(Role::Button)
            .aria_label("Karaoke")
            .aria_selected(enabled)
            .px_2p5()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(if enabled { colors.accent } else { colors.line })
            .bg(if enabled {
                colors.accent.opacity(0.18)
            } else {
                colors.panel.opacity(0.6)
            })
            .text_size(px(11.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(if enabled { colors.accent } else { colors.text })
            .when(remote, |el| el.opacity(0.5))
            .when(!remote, |el| {
                el.cursor_pointer()
                    .on_click(cx.listener(|app, _, _, cx| app.toggle_karaoke(cx)))
            })
            .child("Karaoke");

        let mut container = div().mt_4().flex().flex_col().gap_2();
        let mut row = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap_2()
            .child(toggle);

        if self.karaoke.slider_visible() {
            row = row
                .child(
                    Slider::new(&self.karaoke_vocals)
                        .w(px(96.))
                        .accessibility_label("Vocal level"),
                )
                .child(
                    div()
                        .id("karaoke-vocal-level")
                        .test_support()
                        .role(Role::Status)
                        .aria_label(vocal_label.clone())
                        .text_size(px(11.))
                        .text_color(colors.muted)
                        .child(vocal_label),
                );
        }

        container = container.child(row);

        if let Some(label) = status_label {
            let tone = match &self.karaoke.status {
                KaraokeStatus::Unavailable(_) | KaraokeStatus::Paused => colors.accent,
                _ => colors.muted,
            };
            let mut status_row = div().flex().items_center().flex_wrap().gap_2().child(
                div()
                    .id("karaoke-status")
                    .test_support()
                    .role(Role::Status)
                    .aria_label(label.clone())
                    .text_size(px(11.))
                    .text_color(tone)
                    .child(label),
            );
            if self.karaoke.retry_visible() && !remote {
                status_row = status_row.child(
                    div()
                        .id("karaoke-retry")
                        .test_support()
                        .role(Role::Button)
                        .aria_label("Retry")
                        .px_2()
                        .py_0p5()
                        .rounded_md()
                        .border_1()
                        .border_color(colors.line)
                        .text_size(px(11.))
                        .text_color(colors.text)
                        .cursor_pointer()
                        .on_click(cx.listener(|app, _, _, cx| app.retry_karaoke(cx)))
                        .child("Retry"),
                );
            }
            container = container.child(status_row);
        }

        container.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::KaraokeUi;
    use crate::{karaoke::KaraokeStatus, model::Preferences};

    #[test]
    fn karaoke_ui_transitions_and_labels() {
        let mut prefs = Preferences::default();
        let mut ui = KaraokeUi::default();
        ui.sync_preferences(&prefs);
        assert!(!ui.slider_visible());
        assert_eq!(ui.status_label(), None);

        // Stale status events while disabled are ignored.
        ui.on_status(KaraokeStatus::Active);
        assert_eq!(ui.status_label(), None);

        // Toggle on -> Preparing.
        assert!(ui.toggle(&mut prefs));
        assert!(prefs.karaoke);
        assert!(ui.slider_visible());
        assert_eq!(ui.status_label().as_deref(), Some("Preparing karaoke…"));

        ui.on_status(KaraokeStatus::Downloading {
            downloaded: 25,
            total: Some(100),
        });
        assert_eq!(
            ui.status_label().as_deref(),
            Some("Downloading karaoke model (25%)…")
        );

        ui.on_status(KaraokeStatus::Active);
        assert_eq!(ui.status_label().as_deref(), Some("Karaoke active"));

        ui.on_status(KaraokeStatus::Paused);
        assert_eq!(
            ui.status_label().as_deref(),
            Some("Karaoke paused — device too slow")
        );

        ui.on_status(KaraokeStatus::Unavailable("model missing".into()));
        assert_eq!(
            ui.status_label().as_deref(),
            Some("Karaoke unavailable: model missing")
        );

        ui.set_vocal_gain(1.5, &mut prefs);
        assert_eq!(prefs.karaoke_vocal_gain, 1.0);
        assert_eq!(ui.vocal_level_label(), "Vocals 100%");

        ui.set_vocal_gain(-0.2, &mut prefs);
        assert_eq!(prefs.karaoke_vocal_gain, 0.0);
        assert_eq!(ui.vocal_level_label(), "Vocals 0%");

        // Toggle off -> Off, slider hidden.
        assert!(!ui.toggle(&mut prefs));
        assert!(!prefs.karaoke);
        assert!(!ui.slider_visible());
        assert_eq!(ui.status_label(), None);
    }
}

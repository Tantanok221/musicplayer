use super::*;
use crate::karaoke::KaraokeStatus;

/// Plain state and transition logic for Now Playing karaoke controls,
/// kept independent of GPUI so it can be unit tested directly.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct KaraokeUi {
    pub enabled: bool,
    pub vocal_gain: f32,
    pub status: KaraokeStatus,
    /// The pointer is over the icon, or over the panel above it.
    hover_icon: bool,
    hover_panel: bool,
    /// The vocal slider is being dragged, which may leave the panel.
    adjusting: bool,
}

/// What the bubble above the karaoke icon says without a hover.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct KaraokeNotice {
    pub label: String,
    pub problem: bool,
    pub retry: bool,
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
        self.hover_panel = false;
        self.adjusting = false;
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

    pub(crate) fn hover_icon(&mut self, hovered: bool) {
        self.hover_icon = hovered;
    }

    pub(crate) fn hover_panel(&mut self, hovered: bool) {
        self.hover_panel = hovered;
    }

    pub(crate) fn adjusting(&mut self, adjusting: bool) {
        self.adjusting = adjusting;
    }

    /// The vocal slider above the icon: open while karaoke is on and the
    /// pointer is over the icon or the panel, or the slider is held. Not
    /// when karaoke is unavailable, as there is nothing to adjust.
    pub(crate) fn panel_visible(&self) -> bool {
        self.enabled
            && !matches!(self.status, KaraokeStatus::Unavailable(_))
            && (self.hover_icon || self.hover_panel || self.adjusting)
    }

    /// A closed panel can't be hovered; forget a hover it never saw end.
    pub(crate) fn panel_closed(&mut self) {
        self.hover_panel = false;
    }

    /// What karaoke must tell without a hover: a download in progress, or a
    /// problem. Preparing happens at every song start, so it stays quiet.
    pub(crate) fn notice(&self) -> Option<KaraokeNotice> {
        if !self.enabled {
            return None;
        }
        let (problem, retry) = match self.status {
            KaraokeStatus::Downloading { .. } => (false, false),
            KaraokeStatus::Paused => (true, false),
            KaraokeStatus::Unavailable(_) => (true, true),
            _ => return None,
        };
        Some(KaraokeNotice {
            label: self.status_label()?,
            problem,
            retry,
        })
    }

    /// The status line in the hover panel, while karaoke gets ready.
    pub(crate) fn panel_status(&self) -> Option<String> {
        matches!(self.status, KaraokeStatus::Preparing)
            .then(|| self.status_label())
            .flatten()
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

    /// The karaoke icon for Now Playing. Hovering it while karaoke is on
    /// opens a vocal slider above it; downloads and problems show above it
    /// without a hover.
    pub(super) fn karaoke_controls(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let colors = ink(cx);
        let remote = self.device_status.remote_id().is_some();
        let enabled = self.karaoke.enabled;
        let panel_visible = self.karaoke.panel_visible();
        if !panel_visible {
            self.karaoke.panel_closed();
        }
        let notice = self.karaoke.notice();

        let toggle = div()
            .id("karaoke-toggle")
            .test_support()
            .role(Role::Button)
            .aria_label("Karaoke")
            .aria_selected(enabled)
            .size(px(28.))
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .border_1()
            .border_color(if enabled {
                colors.accent.opacity(0.6)
            } else {
                colors.line.opacity(0.)
            })
            .bg(if enabled {
                colors.accent.opacity(0.18)
            } else {
                colors.panel.opacity(0.)
            })
            .text_color(if enabled { colors.accent } else { colors.muted })
            .child(Icon::new(Glyph::MicVocal).size(px(15.)))
            .on_hover(cx.listener(|app, hovered: &bool, _, cx| {
                app.karaoke.hover_icon(*hovered);
                cx.notify();
            }))
            .when(!enabled, |el| {
                el.tooltip(|window, cx| tooltip::Tooltip::new("Karaoke").build(window, cx))
            })
            .when(remote, |el| el.opacity(0.5))
            .when(!remote, |el| {
                el.cursor_pointer()
                    .hover(|el| el.bg(colors.panel))
                    .on_click(cx.listener(|app, _, _, cx| app.toggle_karaoke(cx)))
            });

        let panel = panel_visible.then(|| {
            let vocal_label = self.karaoke.vocal_level_label();
            div()
                .id("karaoke-panel")
                .test_support()
                .w(px(84.))
                .py_2()
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .rounded_lg()
                .border_1()
                .border_color(colors.line)
                .bg(cx.theme().popover)
                .shadow_lg()
                .child(
                    Slider::new(&self.karaoke_vocals)
                        .vertical()
                        .h(px(88.))
                        .accessibility_label("Vocal level"),
                )
                .child(
                    div()
                        .id("karaoke-vocal-level")
                        .test_support()
                        .role(Role::Status)
                        .aria_label(vocal_label.clone())
                        .text_size(px(10.))
                        .text_color(colors.muted)
                        .child(vocal_label),
                )
                .children(self.karaoke.panel_status().map(|label| {
                    div()
                        .id("karaoke-status")
                        .test_support()
                        .role(Role::Status)
                        .aria_label(label.clone())
                        .px_1()
                        .text_center()
                        .text_size(px(10.))
                        .text_color(colors.muted)
                        .child(label)
                }))
        });

        let notice = notice.map(|notice| {
            div()
                .id("karaoke-notice")
                .test_support()
                .role(Role::Status)
                .aria_label(notice.label.clone())
                .max_w(px(320.))
                .px_2()
                .py_1()
                .flex()
                .items_center()
                .gap_2()
                .rounded_md()
                .border_1()
                .border_color(if notice.problem {
                    colors.accent.opacity(0.6)
                } else {
                    colors.line
                })
                .bg(cx.theme().popover)
                .shadow_md()
                .text_size(px(11.))
                .text_color(if notice.problem {
                    colors.accent
                } else {
                    colors.muted
                })
                .child(div().min_w_0().child(notice.label))
                .when(notice.retry && !remote, |row| {
                    row.child(
                        div()
                            .id("karaoke-retry")
                            .test_support()
                            .role(Role::Button)
                            .aria_label("Retry")
                            .flex_shrink_0()
                            .px_2()
                            .py_0p5()
                            .rounded_md()
                            .border_1()
                            .border_color(colors.line)
                            .text_color(colors.text)
                            .cursor_pointer()
                            .hover(|el| el.bg(colors.panel))
                            .on_click(cx.listener(|app, _, _, cx| app.retry_karaoke(cx)))
                            .child("Retry"),
                    )
                })
        });

        // Floats above the icon, outside the scrolling page. The bottom
        // padding joins it to the icon so the pointer can move up into it.
        let floating = (panel.is_some() || notice.is_some()).then(|| {
            deferred(
                anchored().anchor(Anchor::BottomLeft).child(
                    div()
                        .id("karaoke-floating")
                        .pb_1p5()
                        .flex()
                        .flex_col()
                        .items_start()
                        .gap_1p5()
                        .children(panel)
                        .children(notice)
                        .on_hover(cx.listener(|app, hovered: &bool, _, cx| {
                            app.karaoke.hover_panel(*hovered);
                            cx.notify();
                        })),
                ),
            )
            .with_priority(1)
        });

        div()
            .mt_3()
            .flex()
            .child(div().flex().flex_col().children(floating).child(toggle))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{KaraokeNotice, KaraokeUi};
    use crate::{karaoke::KaraokeStatus, model::Preferences};

    #[test]
    fn karaoke_ui_transitions_and_labels() {
        let mut prefs = Preferences::default();
        let mut ui = KaraokeUi::default();
        ui.sync_preferences(&prefs);
        ui.hover_icon(true);
        assert!(!ui.panel_visible(), "no slider while karaoke is off");
        ui.hover_icon(false);
        assert_eq!(ui.status_label(), None);

        // Stale status events while disabled are ignored.
        ui.on_status(KaraokeStatus::Active);
        assert_eq!(ui.status_label(), None);

        // Toggle on -> Preparing.
        assert!(ui.toggle(&mut prefs));
        assert!(prefs.karaoke);
        assert!(!ui.panel_visible(), "the slider waits for a hover");
        assert_eq!(ui.status_label().as_deref(), Some("Preparing karaoke…"));
        assert_eq!(ui.notice(), None, "preparing stays quiet");
        assert_eq!(ui.panel_status().as_deref(), Some("Preparing karaoke…"));

        // Open while the icon or panel is hovered, or the slider is held.
        ui.hover_icon(true);
        assert!(ui.panel_visible());
        ui.hover_panel(true);
        ui.hover_icon(false);
        assert!(ui.panel_visible());
        ui.adjusting(true);
        ui.hover_panel(false);
        assert!(ui.panel_visible());
        ui.adjusting(false);
        assert!(!ui.panel_visible());

        ui.on_status(KaraokeStatus::Downloading {
            downloaded: 25,
            total: Some(100),
        });
        assert_eq!(
            ui.status_label().as_deref(),
            Some("Downloading karaoke model (25%)…")
        );
        assert_eq!(
            ui.notice(),
            Some(KaraokeNotice {
                label: "Downloading karaoke model (25%)…".into(),
                problem: false,
                retry: false,
            })
        );

        ui.on_status(KaraokeStatus::Active);
        assert_eq!(ui.status_label().as_deref(), Some("Karaoke active"));
        assert_eq!(ui.notice(), None);

        ui.on_status(KaraokeStatus::Paused);
        assert_eq!(
            ui.status_label().as_deref(),
            Some("Karaoke paused — device too slow")
        );

        assert_eq!(
            ui.notice().map(|n| (n.problem, n.retry)),
            Some((true, false))
        );

        ui.on_status(KaraokeStatus::Unavailable("model missing".into()));
        assert_eq!(
            ui.status_label().as_deref(),
            Some("Karaoke unavailable: model missing")
        );
        assert_eq!(
            ui.notice().map(|n| (n.problem, n.retry)),
            Some((true, true))
        );
        ui.hover_icon(true);
        assert!(!ui.panel_visible(), "nothing to adjust while unavailable");
        ui.hover_icon(false);

        ui.set_vocal_gain(1.5, &mut prefs);
        assert_eq!(prefs.karaoke_vocal_gain, 1.0);
        assert_eq!(ui.vocal_level_label(), "Vocals 100%");

        ui.set_vocal_gain(-0.2, &mut prefs);
        assert_eq!(prefs.karaoke_vocal_gain, 0.0);
        assert_eq!(ui.vocal_level_label(), "Vocals 0%");

        // Toggle off -> Off, slider hidden.
        assert!(!ui.toggle(&mut prefs));
        assert!(!prefs.karaoke);
        assert!(!ui.panel_visible());
        assert_eq!(ui.status_label(), None);
        assert_eq!(ui.notice(), None);
    }
}

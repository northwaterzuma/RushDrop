use eframe::egui::Color32;
use mdm_app::store::PersistedState;
use mdm_app::theme::{ThemeMode, ThemePalette, state_badge_for};
use mdm_ipc::TaskState;

fn linearize_channel(c: u8) -> f64 {
    let s = c as f64 / 255.0;
    if s <= 0.03928 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

fn relative_luminance(color: Color32) -> f64 {
    0.2126 * linearize_channel(color.r())
        + 0.7152 * linearize_channel(color.g())
        + 0.0722 * linearize_channel(color.b())
}

fn wcag_contrast(a: Color32, b: Color32) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

const ALL_STATES: [TaskState; 12] = [
    TaskState::HandoffPending,
    TaskState::AwaitingUser,
    TaskState::Queued,
    TaskState::Resolving,
    TaskState::Running,
    TaskState::Pausing,
    TaskState::Paused,
    TaskState::Finishing,
    TaskState::Completed,
    TaskState::Failed,
    TaskState::Cancelling,
    TaskState::Cancelled,
];

fn assert_palette_wcag(name: &str, pal: ThemePalette, dark_mode: bool) {
    let surfaces = [
        ("canvas_bg", pal.canvas_bg),
        ("row_alt_bg", pal.row_alt_bg),
        ("panel_bg", pal.panel_bg),
        ("header_bg", pal.header_bg),
    ];
    let text_tokens = [
        ("text_primary", pal.text_primary),
        ("text_secondary", pal.text_secondary),
        ("text_muted", pal.text_muted),
    ];

    for (t_name, fg) in text_tokens {
        for (s_name, bg) in surfaces {
            let ratio = wcag_contrast(fg, bg);
            assert!(
                ratio >= 4.5,
                "[{name}] {t_name} ({fg:?}) on {s_name} ({bg:?}) contrast {ratio:.2} < 4.5"
            );
        }
    }

    for state in ALL_STATES {
        let (label, fg) = state_badge_for(state, dark_mode);
        for (s_name, bg) in [("canvas_bg", pal.canvas_bg), ("row_alt_bg", pal.row_alt_bg)] {
            let ratio = wcag_contrast(fg, bg);
            assert!(
                ratio >= 4.5,
                "[{name}] badge {state:?} ({label}, {fg:?}) on {s_name} ({bg:?}) contrast {ratio:.2} < 4.5"
            );
        }
    }
}

#[test]
fn light_and_dark_palettes_meet_wcag_aa_contrast() {
    assert_palette_wcag("light", ThemePalette::light(), false);
    assert_palette_wcag("dark", ThemePalette::dark(), true);
}

#[test]
fn theme_mode_serde_and_persisted_state_default_compat() {
    for (mode, expected) in [
        (ThemeMode::Light, "\"light\""),
        (ThemeMode::Dark, "\"dark\""),
        (ThemeMode::System, "\"system\""),
    ] {
        let encoded = serde_json::to_string(&mode).unwrap();
        assert_eq!(encoded, expected);
        let decoded: ThemeMode = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, mode);
        assert_eq!(ThemeMode::parse_str(mode.as_str()), Some(mode));
    }

    // Legacy PersistedState JSON without theme_mode must default to Light.
    let mut val = serde_json::to_value(PersistedState::default()).unwrap();
    val.as_object_mut().unwrap().remove("theme_mode");
    let loaded: PersistedState = serde_json::from_value(val).unwrap();
    assert_eq!(loaded.theme_mode, ThemeMode::Light);
}

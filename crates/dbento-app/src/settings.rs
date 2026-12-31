//! The user's settings file: appearance, the three font choices, density, row colours and how
//! results load, kept in `settings.json` beside the app state.

use std::ops::RangeInclusive;
use std::path::Path;
use std::time::Duration;

use gpui_kit::component::Theme;
use gpui_kit::{App, Global, Pixels, SharedString, px};
use serde::{Deserialize, Deserializer, Serialize};

use crate::crash;
use crate::persist::{LOCK_WAIT, load_shared_json};
use crate::theme::Appearance;

/// The sizes the UI font may take, in pixels.
pub const UI_SIZES: RangeInclusive<u8> = 12..=16;
/// The sizes the editor font may take, in pixels.
pub const EDITOR_SIZES: RangeInclusive<u8> = 10..=24;
/// The sizes the grid font may take, in pixels.
pub const GRID_SIZES: RangeInclusive<u8> = 10..=20;
/// The minutes a paused result may stay open; 0 means never close it.
pub const STREAM_LIFETIMES: RangeInclusive<u32> = 0..=60;
/// The lifetimes the settings control offers, in minutes; Never (0) comes last.
pub const STREAM_LIFETIME_CHOICES: [u32; 6] = [1, 2, 5, 10, 30, 0];
/// The total result memory in GiB before auto-load pauses. Across many tabs the process grew by up
/// to about 2 bytes per counted byte at the peak, and Fetch all can pass the cap by one result's
/// own budget, so 1 GiB keeps the process under 4 GiB.
pub const DEFAULT_RESULTS_MEMORY_GIB: u32 = 1;
/// The GiB the results memory setting may take; 0 means Off.
pub const RESULTS_MEMORY_GIB: RangeInclusive<u32> = 0..=64;
/// The totals the settings control offers, in GiB; Off (0) comes last.
pub const RESULTS_MEMORY_CHOICES: [u32; 6] = [1, 2, 4, 8, 16, 0];

const UI_FAMILY: &str = "Inter";
const MONO_FAMILY: &str = "JetBrains Mono";

/// Everything `settings.json` holds. Unknown top-level fields are kept and written back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "RawSettings")]
pub struct Settings {
    /// The appearance choice.
    pub appearance: Appearance,
    /// The font of the app's chrome.
    pub ui_font: FontChoice,
    /// The font of the SQL editor.
    pub editor_font: FontChoice,
    /// The font of the result grid.
    pub grid_font: FontChoice,
    /// How tightly rows are packed.
    pub density: Density,
    /// Whether explorer and search rows are tinted with their folder's or connection's color.
    pub color_backgrounds: bool,
    /// Whether the app checks for a newer release once a day.
    pub check_for_updates: bool,
    /// Whether a crash leaves a report that the next start offers.
    pub crash_reports: bool,
    /// Whether reaching the end of a result's loaded rows loads more by itself.
    pub load_on_scroll: bool,
    /// Whether a browsed table shows a row of filter fields under its column names.
    pub column_filters: bool,
    /// Minutes a paused result stays open before it closes; 0 means never.
    pub stream_lifetime_minutes: u32,
    /// GiB all open results may hold before auto-load pauses; 0 means Off.
    pub results_memory_gib: u32,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            appearance: Appearance::System,
            ui_font: FontChoice::new(UI_FAMILY, 13),
            editor_font: FontChoice::new(MONO_FAMILY, 12),
            grid_font: FontChoice::new(MONO_FAMILY, 12),
            density: Density::Default,
            color_backgrounds: true,
            check_for_updates: true,
            crash_reports: true,
            load_on_scroll: true,
            column_filters: true,
            stream_lifetime_minutes: 2,
            results_memory_gib: DEFAULT_RESULTS_MEMORY_GIB,
            extra: serde_json::Map::new(),
        }
    }
}

impl Settings {
    /// Every size clamped into its range; families untouched.
    pub fn clamped(mut self) -> Settings {
        let clamp = |size: u8, range: RangeInclusive<u8>| size.clamp(*range.start(), *range.end());
        self.ui_font.size = clamp(self.ui_font.size, UI_SIZES);
        self.editor_font.size = clamp(self.editor_font.size, EDITOR_SIZES);
        self.grid_font.size = clamp(self.grid_font.size, GRID_SIZES);
        self.stream_lifetime_minutes = self
            .stream_lifetime_minutes
            .clamp(*STREAM_LIFETIMES.start(), *STREAM_LIFETIMES.end());
        self.results_memory_gib = self
            .results_memory_gib
            .clamp(*RESULTS_MEMORY_GIB.start(), *RESULTS_MEMORY_GIB.end());
        self
    }

    /// The total result bytes before auto-load pauses, or `None` when Off.
    pub fn results_memory_cap(&self) -> Option<u64> {
        (self.results_memory_gib > 0).then(|| u64::from(self.results_memory_gib) << 30)
    }

    /// How long a paused result stays open, or `None` when it never closes.
    pub fn stream_life(&self) -> Option<Duration> {
        (self.stream_lifetime_minutes > 0)
            .then(|| Duration::from_secs(u64::from(self.stream_lifetime_minutes) * 60))
    }

    /// Row heights for this density: the density's base, raised so the font still fits.
    pub fn metrics(&self) -> Metrics {
        let (grid_base, tree_base) = match self.density {
            Density::Default => (28., 26.),
            Density::Compact => (24., 22.),
        };
        let fit = |size: u8, pad: f32| (size as f32 * 1.25).ceil() + pad;
        Metrics {
            grid_row: px(f32::max(grid_base, fit(self.grid_font.size, 8.))),
            tree_row: px(f32::max(tree_base, fit(self.ui_font.size, 4.))),
        }
    }

    /// Every known field back to its default; the unknown fields stay.
    pub(crate) fn reset_known(&mut self) {
        let extra = std::mem::take(&mut self.extra);
        *self = Settings {
            extra,
            ..Settings::default()
        };
    }

    /// The unknown top-level fields, written back unchanged.
    pub fn extra(&self) -> &serde_json::Map<String, serde_json::Value> {
        &self.extra
    }
}

/// The control's lifetimes: the fixed choices, plus a hand-edited `current` in order before Never.
pub fn stream_lifetime_choices(current: u32) -> Vec<u32> {
    with_current(&STREAM_LIFETIME_CHOICES, current)
}

/// The control's totals: the fixed choices, plus a hand-edited `current` in order before Off.
pub fn results_memory_choices(current: u32) -> Vec<u32> {
    with_current(&RESULTS_MEMORY_CHOICES, current)
}

// The fixed choices end in 0; a value not among them goes before the first larger one or the 0.
fn with_current(fixed: &[u32], current: u32) -> Vec<u32> {
    let mut choices = fixed.to_vec();
    if !choices.contains(&current) {
        let at = choices
            .iter()
            .position(|&m| m == 0 || m > current)
            .unwrap_or(choices.len());
        choices.insert(at, current);
    }
    choices
}

/// A lifetime as the control shows it: "Never" or "{n} min".
pub fn stream_lifetime_label(minutes: u32) -> String {
    match minutes {
        0 => "Never".into(),
        n => format!("{n} min"),
    }
}

/// A total as the control shows it: "Off" or "{n} GiB".
pub fn results_memory_label(gib: u32) -> String {
    match gib {
        0 => "Off".into(),
        n => format!("{n} GiB"),
    }
}

/// A font family by name and a size in whole pixels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FontChoice {
    /// The family name; any string is kept, even one not installed.
    pub family: String,
    /// The size in pixels.
    pub size: u8,
}

impl FontChoice {
    fn new(family: &str, size: u8) -> FontChoice {
        FontChoice {
            family: family.into(),
            size,
        }
    }
}

/// How tightly the grid and tree pack their rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Density {
    /// The standard row heights.
    #[default]
    Default,
    /// Shorter rows.
    Compact,
}

// The file as written, every field optional, so a missing field (or a font missing its
// size) takes that field's own default instead of failing the file.
#[derive(Deserialize, Default)]
#[serde(default)]
struct RawSettings {
    appearance: Option<Appearance>,
    ui_font: Option<RawFont>,
    editor_font: Option<RawFont>,
    grid_font: Option<RawFont>,
    density: Option<Density>,
    color_backgrounds: Option<bool>,
    check_for_updates: Option<bool>,
    crash_reports: Option<bool>,
    load_on_scroll: Option<bool>,
    column_filters: Option<bool>,
    stream_lifetime_minutes: Option<Whole>,
    results_memory_gib: Option<Whole>,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawFont {
    family: Option<String>,
    size: Option<Size>,
}

impl RawFont {
    fn or(self, default: FontChoice) -> FontChoice {
        FontChoice {
            family: self.family.unwrap_or(default.family),
            size: self.size.map_or(default.size, |s| s.0),
        }
    }
}

// Any JSON number, rounded to whole pixels and saturated into a u8; a string fails.
struct Size(u8);

impl<'de> Deserialize<'de> for Size {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Size, D::Error> {
        // `as` saturates out-of-range floats, which clamping then fixes.
        Ok(Size(f64::deserialize(d)?.round() as u8))
    }
}

// Any JSON number, rounded to a whole u32; `as` saturates negatives to 0 and clamping
// bounds the rest.
struct Whole(u32);

impl<'de> Deserialize<'de> for Whole {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Whole, D::Error> {
        Ok(Whole(f64::deserialize(d)?.round() as u32))
    }
}

impl From<RawSettings> for Settings {
    fn from(raw: RawSettings) -> Settings {
        let d = Settings::default();
        let font = |f: Option<RawFont>, default| f.unwrap_or_default().or(default);
        Settings {
            appearance: raw.appearance.unwrap_or(d.appearance),
            ui_font: font(raw.ui_font, d.ui_font),
            editor_font: font(raw.editor_font, d.editor_font),
            grid_font: font(raw.grid_font, d.grid_font),
            density: raw.density.unwrap_or(d.density),
            color_backgrounds: raw.color_backgrounds.unwrap_or(d.color_backgrounds),
            check_for_updates: raw.check_for_updates.unwrap_or(d.check_for_updates),
            crash_reports: raw.crash_reports.unwrap_or(d.crash_reports),
            load_on_scroll: raw.load_on_scroll.unwrap_or(d.load_on_scroll),
            column_filters: raw.column_filters.unwrap_or(d.column_filters),
            stream_lifetime_minutes: raw
                .stream_lifetime_minutes
                .map_or(d.stream_lifetime_minutes, |m| m.0),
            results_memory_gib: raw.results_memory_gib.map_or(d.results_memory_gib, |g| g.0),
            extra: raw.extra,
        }
    }
}

/// A loaded settings file.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsLoad {
    /// The file's settings, clamped, or the defaults.
    pub settings: Settings,
    /// Set when the file could not be used; names the file, never its content.
    pub recovered: Option<String>,
    /// False when the file exists but could not be read: this session must not overwrite it.
    pub writable: bool,
}

/// Reads `path`. Missing: defaults with `appearance = seed`. Parsed: clamped, seed ignored.
/// Unparseable: moved to `settings.json.bad`, defaults (seed ignored). Unreadable, or unparseable
/// while another window writes it: defaults, not writable.
pub fn load(path: &Path, seed: Appearance) -> SettingsLoad {
    let missing = matches!(path.try_exists(), Ok(false));
    let loaded = load_shared_json::<Settings>(path, LOCK_WAIT);
    let mut settings = loaded.value.clamped();
    if missing {
        settings.appearance = seed;
    }
    // A recovered file that is still in place was not set aside, so it was never read and
    // must survive this session.
    let writable = loaded.recovered.is_none() || matches!(path.try_exists(), Ok(false));
    SettingsLoad {
        settings,
        recovered: loaded.recovered,
        writable,
    }
}

/// Sizes of the density-dependent rows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Metrics {
    /// The height of a result grid row and its header.
    pub grid_row: Pixels,
    /// The height of a schema tree row.
    pub tree_row: Pixels,
}

impl Default for Metrics {
    fn default() -> Metrics {
        Settings::default().metrics()
    }
}

// The settings last applied, kept so a theme reload can put the fonts back.
struct Applied(Settings);
impl Global for Applied {}

/// Stores `settings` as the applied set, tells the crash hook whether it may report, and puts
/// the fonts on the kit Theme (font_family/font_size from ui_font,
/// mono_font_family/mono_font_size from editor_font).
pub fn apply(settings: &Settings, cx: &mut App) {
    crash::set_enabled(settings.crash_reports);
    cx.set_global(Applied(settings.clone()));
    reapply(cx);
}

/// Puts the applied fonts back on the Theme after something reloaded it; no-op before any apply.
pub fn reapply(cx: &mut App) {
    let Some(Applied(s)) = cx.try_global::<Applied>() else {
        return;
    };
    let (ui, editor) = (s.ui_font.clone(), s.editor_font.clone());
    Theme::update(cx, |t| {
        t.font_family = ui.family.into();
        t.font_size = px(ui.size.into());
        t.mono_font_family = editor.family.into();
        t.mono_font_size = px(editor.size.into());
    });
}

/// The applied metrics, or `Metrics::default()` before any apply.
pub fn active_metrics(cx: &App) -> Metrics {
    cx.try_global::<Applied>()
        .map_or_else(Metrics::default, |a| a.0.metrics())
}

/// Whether rows take their folder's or connection's tint; on before any apply.
pub fn color_backgrounds(cx: &App) -> bool {
    cx.try_global::<Applied>()
        .is_none_or(|a| a.0.color_backgrounds)
}

/// The applied grid font, or the theme mono font before any apply.
pub fn grid_font(cx: &App) -> (SharedString, Pixels) {
    match cx.try_global::<Applied>() {
        Some(Applied(s)) => (
            s.grid_font.family.clone().into(),
            px(s.grid_font.size.into()),
        ),
        None => {
            let t = Theme::global(cx);
            (t.mono_font_family.clone(), t.mono_font_size)
        }
    }
}

//! The colour tokens of the design and their mapping onto gpui-component's theme, so its
//! components (buttons, inputs, lists, dialogs) wear the StreamGG look. Radius 0 everywhere.
//!
//! Views read the tokens with `Palette::global(cx)`; gpui-component's own colours follow from
//! [`init`]. The design defines the dark studio only: [`Palette::for_mode`] answers the dark palette
//! for both modes until the design canvas has a light one.

use gpui::{App, Global, Hsla, px, rgb};
use gpui_component::{Theme, ThemeMode};

/// The design's colour tokens, by their names there.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // The whole set; the screens read the rest as they are ported.
pub struct Palette {
    pub ground: Hsla,
    pub surface: Hsla,
    pub surface_raised: Hsla,
    pub border: Hsla,
    pub border_strong: Hsla,
    pub text: Hsla,
    pub text_2: Hsla,
    pub text_3: Hsla,
    pub text_soft: Hsla,
    pub accent: Hsla,
    pub accent_hover: Hsla,
    pub on_accent: Hsla,
    pub accent_tint: Hsla,
    pub accent_border: Hsla,
    pub accent_dim: Hsla,
    pub pending: Hsla,
    pub danger: Hsla,
    pub danger_tint: Hsla,
    pub danger_border: Hsla,
    pub info: Hsla,
    /// The LIVE badge and the "End stream" button only.
    pub live: Hsla,
}

impl Global for Palette {}

impl Palette {
    pub fn dark() -> Self {
        let c = |hex| Hsla::from(rgb(hex));
        Self {
            ground: c(0x0B0B0C),
            surface: c(0x141414),
            surface_raised: c(0x1C1C1C),
            border: c(0x2A2A2A),
            border_strong: c(0x3A3A38),
            text: c(0xEDEBE4),
            text_2: c(0xA8A8A0),
            text_3: c(0x8F8F87),
            text_soft: c(0xC9C7BF),
            accent: c(0xC6F24E),
            accent_hover: c(0xDDFB86),
            on_accent: c(0x0B0B0C),
            accent_tint: c(0x1A1E0F),
            accent_border: c(0x3A4A1A),
            accent_dim: c(0x5F7A22),
            pending: c(0xF2B544),
            danger: c(0xFF7A66),
            danger_tint: c(0x2B1512),
            danger_border: c(0x5A2A24),
            info: c(0x7AB8FF),
            live: c(0xFF5A4D),
        }
    }

    /// The palette for `mode`. shortcut: the design has no light palette, so light gets the dark
    /// one; add `Palette::light` here once the design canvas defines it.
    pub fn for_mode(_mode: ThemeMode) -> Self {
        Self::dark()
    }

    pub fn global(cx: &App) -> &Self {
        cx.global::<Self>()
    }
}

/// Base UI text size.
pub const TEXT_SIZE: f32 = 13.;
/// gpui-component's rem: its menus, inputs and tooltips draw `text_sm` (0.875 rem), which is
/// the design's 14px for menu rows. The app's own text is sized in px from `TEXT_SIZE`.
const REM: f32 = 16.;
/// Every control is this tall.
pub const CONTROL_HEIGHT: f32 = 44.;

/// Installs the palette for `mode` and maps it onto gpui-component's theme. Call it after
/// `gpui_component::init`, and again when the mode changes.
pub fn init(mode: ThemeMode, cx: &mut App) {
    load_fonts(cx);
    let p = Palette::for_mode(mode);
    Theme::change(mode, None, cx);
    // `update`, not `global_mut`: it carries the colours into the tokens the components read.
    Theme::update(cx, |theme| apply(&p, theme));
    cx.set_global(p);
}

/// The design's typefaces, bundled (OFL-1.1, `assets/fonts/OFL.txt`): Latin and Vietnamese
/// subsets at the weights the design uses. Text in other scripts
/// (Thai, Chinese, Japanese, Korean) falls back to the system's fonts.
pub const SANS: &str = "Plus Jakarta Sans";
pub const MONO: &str = "JetBrains Mono";
pub const DISPLAY: &str = "Unbounded";

fn load_fonts(cx: &mut App) {
    macro_rules! fonts {
        ($($file:literal),*) => {
            vec![$(std::borrow::Cow::Borrowed(
                include_bytes!(concat!("../assets/fonts/", $file, ".ttf")).as_slice(),
            )),*]
        };
    }
    let fonts = fonts![
        "plus-jakarta-sans-latin-400-normal",
        "plus-jakarta-sans-latin-500-normal",
        "plus-jakarta-sans-latin-600-normal",
        "unbounded-latin-600-normal",
        "jetbrains-mono-latin-400-normal",
        "jetbrains-mono-latin-500-normal"
    ];
    // Without them the system font shows; nothing else depends on them.
    if let Err(error) = cx.text_system().add_fonts(fonts) {
        log::warn!("the bundled fonts were not loaded: {error}");
    }
}

fn apply(p: &Palette, theme: &mut Theme) {
    theme.radius = px(0.);
    theme.radius_lg = px(0.);
    theme.shadow = false;
    theme.font_size = px(REM);
    theme.font_family = SANS.into();
    theme.mono_font_family = MONO.into();
    let colors = &mut theme.colors;
    colors.background = p.ground;
    colors.foreground = p.text;
    colors.border = p.border;
    colors.input = p.border_strong;
    colors.ring = p.accent;
    colors.caret = p.text;
    colors.selection = p.accent_dim;
    colors.muted = p.surface;
    colors.muted_foreground = p.text_2;
    colors.accent = p.surface_raised;
    colors.accent_foreground = p.text;
    colors.primary = p.accent;
    colors.primary_hover = p.accent_hover;
    colors.primary_active = p.accent;
    colors.primary_foreground = p.on_accent;
    colors.secondary = p.surface;
    colors.secondary_hover = p.surface_raised;
    colors.secondary_active = p.surface_raised;
    colors.secondary_foreground = p.text;
    // gpui-component draws `danger` as text and icons (destructive menu rows, form errors); the
    // danger buttons take the `button_danger` tokens below.
    colors.danger = p.danger;
    colors.danger_hover = p.danger_tint;
    colors.danger_active = p.danger_tint;
    colors.danger_foreground = p.ground;
    colors.warning = p.pending;
    colors.info = p.info;
    colors.success = p.accent;
    colors.link = p.accent;
    colors.link_hover = p.accent_hover;
    colors.link_active = p.accent;
    colors.popover = p.ground;
    colors.popover_foreground = p.text;
    colors.list = p.ground;
    colors.list_hover = p.surface;
    colors.list_active = p.surface_raised;
    colors.list_active_border = p.accent;
    colors.sidebar = p.ground;
    colors.sidebar_foreground = p.text_2;
    colors.sidebar_border = p.border;
    colors.title_bar = p.ground;
    colors.title_bar_border = p.border;
    colors.status_bar = p.ground;
    colors.status_bar_border = p.border;
    colors.tab_bar = p.ground;
    colors.tab = p.ground;
    colors.tab_active = p.surface_raised;
    colors.tab_foreground = p.text_2;
    colors.tab_active_foreground = p.text;
    colors.slider_bar = p.accent;
    colors.slider_thumb = p.text;
    colors.switch = p.border_strong;
    colors.scrollbar_thumb = p.border_strong;
    colors.window_border = p.border;
    // Buttons: primary is `accent` (Go Live), the default is a `surface` control, destructive is
    // the `danger-tint` fill with `danger` text.
    colors.button = p.surface;
    colors.button_hover = p.surface_raised;
    colors.button_active = p.surface_raised;
    colors.button_foreground = p.text;
    colors.button_primary = p.accent;
    colors.button_primary_hover = p.accent_hover;
    colors.button_primary_active = p.accent;
    colors.button_primary_foreground = p.on_accent;
    colors.button_secondary = p.surface;
    colors.button_secondary_hover = p.surface_raised;
    colors.button_secondary_active = p.surface_raised;
    colors.button_secondary_foreground = p.text;
    colors.button_danger = p.danger_tint;
    colors.button_danger_hover = p.danger_tint;
    colors.button_danger_active = p.danger_tint;
    colors.button_danger_foreground = p.danger;
}

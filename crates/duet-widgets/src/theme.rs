// SPDX-License-Identifier: MIT
//! Theme façade over `gpui_component::theme` (R-G7), plus Duet's own
//! documented token set (T-4.1.5, `docs/config-schema.md` §4).
//!
//! `ActiveTheme`/`Theme`/`ThemeMode` are `gpui-component`'s own theme
//! plumbing (light/dark mode switching, the ~90-field `ThemeColor` widgets
//! read from); re-exported here per the same "no crate but this one writes
//! `use gpui_component::...`" rule the rest of this façade enforces.
//! [`TokenPalette`] is different: it is Duet's *own* ~48-token
//! color/spacing palette, specified in full by `docs/config-schema.md` §4
//! (not invented here), loaded from `themes/*.toml` via
//! `duet-config::theme::ThemeTokensDocument` and applied on top of
//! `gpui-component`'s theme so the two stay visually coherent. See
//! [`TokenPalette::install`] for how the two meet.

use std::collections::HashMap;

use gpui::{App, Global, Hsla, Pixels, Rgba, px};

pub use gpui_component::{ActiveTheme, Theme, ThemeMode};

/// One color token's canonical name (`docs/config-schema.md` §4's `[color]`
/// table) paired with a mutable accessor into [`ColorTokens`]. Used to drive
/// [`ColorTokens::apply_overrides`] and [`ColorTokens::built_in`] from one
/// list instead of duplicating the 35 names across several match arms.
type ColorField = (&'static str, fn(&mut ColorTokens) -> &mut Hsla);
type SyntaxField = (&'static str, fn(&mut SyntaxTokens) -> &mut Hsla);
type SpacingField = (&'static str, fn(&mut SpacingTokens) -> &mut Pixels);

/// Duet's `[color]` token set, verbatim per `docs/config-schema.md` §4 (35
/// tokens). Every field name matches that document's token name exactly.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorTokens {
    pub panel_bg_active: Hsla,
    pub panel_bg_inactive: Hsla,
    pub panel_fg_active: Hsla,
    pub panel_fg_inactive: Hsla,
    pub cursor_bg: Hsla,
    pub cursor_fg: Hsla,
    /// The cursor row of the *inactive* (target) panel, drawn as a
    /// frame in this colour over the row's own background (Total
    /// Commander draws a dotted frame there), so the active panel is the
    /// only one with a filled cursor (FR-NAV-02). A non-text indicator:
    /// kept at 3:1 or better against `panel_bg_active`,
    /// `panel_bg_inactive`, `selection_bg` and the row hover colour in
    /// both built-in themes. A theme file that sets `cursor_bg` but not
    /// this token uses its `cursor_bg` here.
    pub cursor_inactive: Hsla,
    pub selection_bg: Hsla,
    pub selection_fg: Hsla,
    pub header_bg: Hsla,
    pub header_fg: Hsla,
    pub statusbar_bg: Hsla,
    pub statusbar_fg: Hsla,
    pub border_default: Hsla,
    pub border_focus: Hsla,
    pub scrollbar_thumb: Hsla,
    pub scrollbar_track: Hsla,
    pub accent: Hsla,
    pub error: Hsla,
    pub warning: Hsla,
    /// Warning-coloured *text* on `panel_bg_active`/`dialog_bg`. `warning`
    /// is a fill/accent hue and too light to read as text on the light
    /// theme (about 2.3:1); this one keeps text at WCAG AA (4.5:1) or
    /// better in both built-in themes.
    pub warning_fg: Hsla,
    pub success: Hsla,
    pub info: Hsla,
    pub link: Hsla,
    pub dialog_bg: Hsla,
    pub dialog_fg: Hsla,
    pub tooltip_bg: Hsla,
    pub tooltip_fg: Hsla,
    pub tab_active_bg: Hsla,
    pub tab_inactive_bg: Hsla,
    pub progress_bar: Hsla,
    pub progress_track: Hsla,
    pub disabled_fg: Hsla,
    pub icon_folder: Hsla,
    pub icon_file: Hsla,
}

/// Duet's `[syntax]` token set, verbatim per `docs/config-schema.md` §4 (8
/// tokens).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SyntaxTokens {
    pub keyword: Hsla,
    pub string: Hsla,
    pub comment: Hsla,
    pub number: Hsla,
    pub function: Hsla,
    pub r#type: Hsla,
    pub diff_add: Hsla,
    pub diff_remove: Hsla,
}

/// Duet's `[spacing]` token set, verbatim per `docs/config-schema.md` §4 (8
/// tokens, integer px at 1x scale -- HiDPI scaling is applied at render
/// time by GPUI, not baked into the theme, per that section's note).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpacingTokens {
    pub xs: Pixels,
    pub sm: Pixels,
    pub md: Pixels,
    pub lg: Pixels,
    pub xl: Pixels,
    pub radius_sm: Pixels,
    pub radius_md: Pixels,
    pub radius_lg: Pixels,
}

/// The full Duet token palette: `docs/config-schema.md` §4's `[color]` +
/// `[syntax]` + `[spacing]` tables, resolved to real `gpui` values.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TokenPalette {
    pub color: ColorTokens,
    pub syntax: SyntaxTokens,
    pub spacing: SpacingTokens,
}

impl Global for TokenPalette {}

/// Transient interaction state layered on top of whichever theme is
/// currently installed -- distinct from [`TokenPalette`] itself, which
/// represents the *configured* theme (swapped wholesale on a theme
/// change, T-4.1.5's hot reload). See [`suppress_row_hover`]'s own doc
/// comment for what this exists to fix.
struct HoverSuppression {
    /// The real, configured `table_hover` color -- captured whenever
    /// [`TokenPalette::install`] computes it, so [`unsuppress_row_hover`]
    /// has something to restore regardless of which theme was active
    /// when suppression started.
    real_table_hover: Hsla,
    suppressed: bool,
}

impl Global for HoverSuppression {}

/// The background of a row under the mouse: `tab_active_bg`, in a light theme
/// half way to the panel's own. Marked rows (`selection_bg`) are darker than
/// the panel there too, and would look nearly the same.
fn row_hover(color: &ColorTokens) -> Hsla {
    let (hover, panel) = (color.tab_active_bg.to_rgb(), color.panel_bg_active.to_rgb());
    if color.panel_bg_active.l < 0.5 {
        return color.tab_active_bg;
    }
    Hsla::from(Rgba {
        r: (hover.r + panel.r) / 2.,
        g: (hover.g + panel.g) / 2.,
        b: (hover.b + panel.b) / 2.,
        a: hover.a,
    })
}

/// Fully transparent -- what [`suppress_row_hover`] swaps `table_hover`
/// to. Alpha `0.0` paints nothing no matter what `h`/`s`/`l` are, which is
/// what makes this work as a *global* override: a single flat color can't
/// otherwise be "invisible" against every row's own different background
/// (cursor/selected/stripe/plain all differ), but full transparency is
/// invisible against all of them at once.
const HOVER_SUPPRESSED_COLOR: Hsla = Hsla {
    h: 0.,
    s: 0.,
    l: 0.,
    a: 0.,
};

/// `#rrggbb`/`#rrggbbaa` -> [`Hsla`]. Returns `None` (rather than a hard
/// error) on a malformed hex string so one bad token in a hand-edited
/// theme file degrades to the built-in default for that token instead of
/// failing the whole load -- consistent with `duet-config::watch`'s own
/// "a malformed reload does not tear down the running config" posture.
fn parse_hex(hex: &str) -> Option<Hsla> {
    Rgba::try_from(hex).ok().map(Hsla::from)
}

macro_rules! color_fields {
    ($($name:literal => $field:ident),+ $(,)?) => {
        &[$(($name, (|t: &mut ColorTokens| &mut t.$field) as fn(&mut ColorTokens) -> &mut Hsla)),+]
    };
}

macro_rules! syntax_fields {
    ($($name:literal => $field:ident),+ $(,)?) => {
        &[$(($name, (|t: &mut SyntaxTokens| &mut t.$field) as fn(&mut SyntaxTokens) -> &mut Hsla)),+]
    };
}

macro_rules! spacing_fields {
    ($($name:literal => $field:ident),+ $(,)?) => {
        &[$(($name, (|t: &mut SpacingTokens| &mut t.$field) as fn(&mut SpacingTokens) -> &mut Pixels)),+]
    };
}

/// `(token name, accessor)` for every [`ColorTokens`] field, in
/// `docs/config-schema.md` §4's own order.
const COLOR_FIELDS: &[ColorField] = color_fields! {
    "panel_bg_active" => panel_bg_active,
    "panel_bg_inactive" => panel_bg_inactive,
    "panel_fg_active" => panel_fg_active,
    "panel_fg_inactive" => panel_fg_inactive,
    "cursor_bg" => cursor_bg,
    "cursor_fg" => cursor_fg,
    "cursor_inactive" => cursor_inactive,
    "selection_bg" => selection_bg,
    "selection_fg" => selection_fg,
    "header_bg" => header_bg,
    "header_fg" => header_fg,
    "statusbar_bg" => statusbar_bg,
    "statusbar_fg" => statusbar_fg,
    "border_default" => border_default,
    "border_focus" => border_focus,
    "scrollbar_thumb" => scrollbar_thumb,
    "scrollbar_track" => scrollbar_track,
    "accent" => accent,
    "error" => error,
    "warning" => warning,
    "warning_fg" => warning_fg,
    "success" => success,
    "info" => info,
    "link" => link,
    "dialog_bg" => dialog_bg,
    "dialog_fg" => dialog_fg,
    "tooltip_bg" => tooltip_bg,
    "tooltip_fg" => tooltip_fg,
    "tab_active_bg" => tab_active_bg,
    "tab_inactive_bg" => tab_inactive_bg,
    "progress_bar" => progress_bar,
    "progress_track" => progress_track,
    "disabled_fg" => disabled_fg,
    "icon_folder" => icon_folder,
    "icon_file" => icon_file,
};

/// `(token name, accessor)` for every [`SyntaxTokens`] field.
const SYNTAX_FIELDS: &[SyntaxField] = syntax_fields! {
    "keyword" => keyword,
    "string" => string,
    "comment" => comment,
    "number" => number,
    "function" => function,
    "type" => r#type,
    "diff_add" => diff_add,
    "diff_remove" => diff_remove,
};

/// `(token name, accessor)` for every [`SpacingTokens`] field.
const SPACING_FIELDS: &[SpacingField] = spacing_fields! {
    "xs" => xs,
    "sm" => sm,
    "md" => md,
    "lg" => lg,
    "xl" => xl,
    "radius_sm" => radius_sm,
    "radius_md" => radius_md,
    "radius_lg" => radius_lg,
};

/// Built-in dark palette: `docs/config-schema.md` §4's worked example,
/// verbatim (Catppuccin Mocha's published hex values -- that document's
/// example already *is* that palette; kept byte-for-byte identical rather
/// than re-deriving it).
fn built_in_dark_hex() -> (
    HashMap<&'static str, &'static str>,
    HashMap<&'static str, &'static str>,
) {
    let color = HashMap::from([
        ("panel_bg_active", "#1e1e2e"),
        ("panel_bg_inactive", "#181825"),
        ("panel_fg_active", "#cdd6f4"),
        ("panel_fg_inactive", "#a6adc8"),
        ("cursor_bg", "#89b4fa"),
        ("cursor_fg", "#1e1e2e"),
        ("cursor_inactive", "#89b4fa"),
        ("selection_bg", "#45475a"),
        ("selection_fg", "#cdd6f4"),
        ("header_bg", "#181825"),
        ("header_fg", "#bac2de"),
        ("statusbar_bg", "#11111b"),
        ("statusbar_fg", "#cdd6f4"),
        ("border_default", "#313244"),
        ("border_focus", "#89b4fa"),
        ("scrollbar_thumb", "#45475a"),
        ("scrollbar_track", "#181825"),
        ("accent", "#89b4fa"),
        ("error", "#f38ba8"),
        ("warning", "#f9e2af"),
        ("warning_fg", "#f9e2af"),
        ("success", "#a6e3a1"),
        ("info", "#89dceb"),
        ("link", "#74c7ec"),
        ("dialog_bg", "#1e1e2e"),
        ("dialog_fg", "#cdd6f4"),
        ("tooltip_bg", "#11111b"),
        ("tooltip_fg", "#cdd6f4"),
        ("tab_active_bg", "#313244"),
        ("tab_inactive_bg", "#181825"),
        ("progress_bar", "#89b4fa"),
        ("progress_track", "#313244"),
        ("disabled_fg", "#6c7086"),
        ("icon_folder", "#89b4fa"),
        ("icon_file", "#bac2de"),
    ]);
    let syntax = HashMap::from([
        ("keyword", "#cba6f7"),
        ("string", "#a6e3a1"),
        ("comment", "#6c7086"),
        ("number", "#fab387"),
        ("function", "#89b4fa"),
        ("type", "#f9e2af"),
        ("diff_add", "#a6e3a1"),
        ("diff_remove", "#f38ba8"),
    ]);
    (color, syntax)
}

/// Built-in light palette: Catppuccin Latte, the official light counterpart
/// to Mocha (same open, MIT-licensed palette family the dark default
/// already uses), mapped token-for-token onto the same semantic roles as
/// [`built_in_dark_hex`] so switching modes changes *lightness*, not which
/// role each hue plays. `docs/config-schema.md` §4 only worked-examples the
/// dark variant; this is Duet's own choice of light complement, kept
/// internally consistent with it rather than an unrelated palette.
fn built_in_light_hex() -> (
    HashMap<&'static str, &'static str>,
    HashMap<&'static str, &'static str>,
) {
    let color = HashMap::from([
        ("panel_bg_active", "#eff1f5"),
        ("panel_bg_inactive", "#e6e9ef"),
        ("panel_fg_active", "#4c4f69"),
        ("panel_fg_inactive", "#5c5f77"),
        // Latte's blue (#1e66f5) a shade darker, so `cursor_fg` on it
        // reaches WCAG AA (4.9:1; Latte's own pair is 4.3:1).
        ("cursor_bg", "#1a5fe6"),
        ("cursor_fg", "#eff1f5"),
        ("cursor_inactive", "#1a52c4"),
        ("selection_bg", "#bcc0cc"),
        // Latte's text (#4c4f69) darker: that is 4.4:1 on `selection_bg`.
        ("selection_fg", "#3c3f57"),
        ("header_bg", "#e6e9ef"),
        // Latte's subtext1 rather than subtext0 (#6c6f85, 4.1:1), for AA.
        ("header_fg", "#5c5f77"),
        ("statusbar_bg", "#dce0e8"),
        ("statusbar_fg", "#4c4f69"),
        ("border_default", "#ccd0da"),
        ("border_focus", "#1e66f5"),
        ("scrollbar_thumb", "#bcc0cc"),
        ("scrollbar_track", "#e6e9ef"),
        // As text, on the panel and on the key bar, this reaches AA; Latte's
        // blue (#1e66f5) is 4.3:1 and 3.7:1 there.
        ("accent", "#1a57d6"),
        ("error", "#d20f39"),
        ("warning", "#df8e1d"),
        ("warning_fg", "#7f5400"),
        // Latte's green and sky (#40a02b, #04a5e5) darker: as icons on
        // `dialog_bg` they have to reach 3:1.
        ("success", "#37891f"),
        ("info", "#0480b3"),
        ("link", "#209fb5"),
        ("dialog_bg", "#eff1f5"),
        ("dialog_fg", "#4c4f69"),
        ("tooltip_bg", "#dce0e8"),
        ("tooltip_fg", "#4c4f69"),
        ("tab_active_bg", "#ccd0da"),
        ("tab_inactive_bg", "#e6e9ef"),
        ("progress_bar", "#1e66f5"),
        ("progress_track", "#ccd0da"),
        ("disabled_fg", "#9ca0b0"),
        ("icon_folder", "#1e66f5"),
        ("icon_file", "#6c6f85"),
    ]);
    let syntax = HashMap::from([
        ("keyword", "#8839ef"),
        ("string", "#40a02b"),
        ("comment", "#9ca0b0"),
        ("number", "#fe640b"),
        ("function", "#1e66f5"),
        ("type", "#df8e1d"),
        ("diff_add", "#40a02b"),
        ("diff_remove", "#d20f39"),
    ]);
    (color, syntax)
}

/// Spacing is density-independent of the color scheme -- both built-in
/// variants share `docs/config-schema.md` §4's spacing scale.
fn built_in_spacing() -> HashMap<&'static str, f64> {
    HashMap::from([
        ("xs", 2.0),
        ("sm", 4.0),
        ("md", 8.0),
        ("lg", 16.0),
        ("xl", 24.0),
        ("radius_sm", 2.0),
        ("radius_md", 4.0),
        ("radius_lg", 8.0),
    ])
}

impl ColorTokens {
    fn from_hex_map(defaults: &HashMap<&'static str, &'static str>) -> Self {
        let mut tokens = Self::zeroed();
        for &(name, accessor) in COLOR_FIELDS {
            if let Some(hex) = defaults.get(name).and_then(|h| parse_hex(h)) {
                *accessor(&mut tokens) = hex;
            }
        }
        tokens
    }

    fn zeroed() -> Self {
        let black = Hsla {
            h: 0.,
            s: 0.,
            l: 0.,
            a: 1.,
        };
        Self {
            panel_bg_active: black,
            panel_bg_inactive: black,
            panel_fg_active: black,
            panel_fg_inactive: black,
            cursor_bg: black,
            cursor_fg: black,
            cursor_inactive: black,
            selection_bg: black,
            selection_fg: black,
            header_bg: black,
            header_fg: black,
            statusbar_bg: black,
            statusbar_fg: black,
            border_default: black,
            border_focus: black,
            scrollbar_thumb: black,
            scrollbar_track: black,
            accent: black,
            error: black,
            warning: black,
            warning_fg: black,
            success: black,
            info: black,
            link: black,
            dialog_bg: black,
            dialog_fg: black,
            tooltip_bg: black,
            tooltip_fg: black,
            tab_active_bg: black,
            tab_inactive_bg: black,
            progress_bar: black,
            progress_track: black,
            disabled_fg: black,
            icon_folder: black,
            icon_file: black,
        }
    }
}

impl SyntaxTokens {
    fn from_hex_map(defaults: &HashMap<&'static str, &'static str>) -> Self {
        let black = Hsla {
            h: 0.,
            s: 0.,
            l: 0.,
            a: 1.,
        };
        let mut tokens = Self {
            keyword: black,
            string: black,
            comment: black,
            number: black,
            function: black,
            r#type: black,
            diff_add: black,
            diff_remove: black,
        };
        for &(name, accessor) in SYNTAX_FIELDS {
            if let Some(hex) = defaults.get(name).and_then(|h| parse_hex(h)) {
                *accessor(&mut tokens) = hex;
            }
        }
        tokens
    }
}

impl SpacingTokens {
    fn from_px_map(defaults: &HashMap<&'static str, f64>) -> Self {
        let mut tokens = Self {
            xs: px(0.),
            sm: px(0.),
            md: px(0.),
            lg: px(0.),
            xl: px(0.),
            radius_sm: px(0.),
            radius_md: px(0.),
            radius_lg: px(0.),
        };
        for &(name, accessor) in SPACING_FIELDS {
            if let Some(&value) = defaults.get(name) {
                *accessor(&mut tokens) = px(value as f32);
            }
        }
        tokens
    }
}

impl TokenPalette {
    /// The built-in default palette for `mode` -- Catppuccin Mocha (dark,
    /// `docs/config-schema.md` §4's own worked example) or Catppuccin Latte
    /// (light, Duet's chosen complement). Used before any `themes/*.toml`
    /// override is applied.
    pub fn built_in(mode: ThemeMode) -> Self {
        let (color_hex, syntax_hex) = if mode.is_dark() {
            built_in_dark_hex()
        } else {
            built_in_light_hex()
        };
        let spacing_hex = built_in_spacing();
        Self {
            color: ColorTokens::from_hex_map(&color_hex),
            syntax: SyntaxTokens::from_hex_map(&syntax_hex),
            spacing: SpacingTokens::from_px_map(&spacing_hex),
        }
    }

    /// Overrides whichever tokens `color`/`syntax`/`spacing` specify (by
    /// the documented token name, matching a loaded
    /// `duet_config::theme::ThemeTokensDocument`'s three tables), leaving
    /// every other token at its current (built-in default) value --
    /// `docs/config-schema.md` §4's "custom theme file ... overriding the
    /// built-in default where the file specifies them". A malformed hex
    /// value for a given token is skipped (see [`parse_hex`]), not fatal to
    /// the rest of the load.
    pub fn apply_overrides(
        &mut self,
        color: &HashMap<String, String>,
        syntax: &HashMap<String, String>,
        spacing: &HashMap<String, f64>,
    ) {
        for &(name, accessor) in COLOR_FIELDS {
            if let Some(hsla) = color.get(name).and_then(|h| parse_hex(h)) {
                *accessor(&mut self.color) = hsla;
            }
        }
        // `cursor_inactive` is newer than most theme files: one that sets
        // its own `cursor_bg` but not `cursor_inactive` gets its own cursor
        // colour for the inactive frame, not the built-in blue.
        let own = |name: &str| color.get(name).and_then(|h| parse_hex(h));
        if own("cursor_inactive").is_none()
            && let Some(cursor_bg) = own("cursor_bg")
        {
            self.color.cursor_inactive = cursor_bg;
        }
        for &(name, accessor) in SYNTAX_FIELDS {
            if let Some(hsla) = syntax.get(name).and_then(|h| parse_hex(h)) {
                *accessor(&mut self.syntax) = hsla;
            }
        }
        for &(name, accessor) in SPACING_FIELDS {
            if let Some(&value) = spacing.get(name) {
                *accessor(&mut self.spacing) = px(value as f32);
            }
        }
    }

    /// Installs `self` as the process-wide [`TokenPalette`] global (read
    /// back via [`TokenPalette::current`]) and maps a representative subset
    /// of its tokens onto `gpui-component`'s own [`Theme`]/`ThemeColor` so
    /// façade widgets (Input, Table, ...) stay visually coherent with
    /// Duet's palette rather than showing gpui-component's unrelated
    /// built-in colors alongside it. Not an exhaustive field-for-field
    /// mapping (`ThemeColor` has roughly 90 fields to this palette's ~40;
    /// only the roles Duet's current shell surfaces -- panel/status/border/
    /// accent/danger chrome -- are mapped), but every mapped field is a
    /// real, named correspondence, not a placeholder.
    pub fn install(self, cx: &mut App) {
        if cx.has_global::<Theme>() {
            let theme = Theme::global_mut(cx);
            theme.background = self.color.panel_bg_active;
            theme.foreground = self.color.panel_fg_active;
            theme.border = self.color.border_default;
            theme.ring = self.color.border_focus;
            theme.muted = self.color.panel_bg_inactive;
            theme.muted_foreground = self.color.panel_fg_inactive;
            theme.accent = self.color.accent;
            theme.primary = self.color.accent;
            theme.primary_foreground = self.color.panel_bg_active;
            theme.danger = self.color.error;
            theme.danger_foreground = self.color.panel_bg_active;
            theme.info = self.color.info;
            // The icons of notifications: `warning` itself is too light to
            // see on the light theme's popover.
            theme.warning = self.color.warning_fg;
            theme.success = self.color.success;
            theme.link = self.color.link;
            theme.selection = self.color.selection_bg;
            theme.popover = self.color.dialog_bg;
            theme.popover_foreground = self.color.dialog_fg;
            theme.scrollbar_thumb = self.color.scrollbar_thumb;
            theme.scrollbar = self.color.scrollbar_track;
            theme.progress_bar = self.color.progress_bar;
            theme.input = self.color.border_default;
            theme.caret = self.color.cursor_bg;
            // T-4.3.8 UAT: `Table`'s own row-hover style (`table_hover`)
            // replaces a row's background outright -- it doesn't touch
            // text color, and it applies the same way to every row (the
            // cursor's fill is drawn over it, see `FileTableDelegate::
            // render_tr`). That rules out a light/bright hover color
            // (a first attempt using `info`, a light "sky" cyan, made
            // hovering any *ordinary* row -- by far the common case --
            // show `panel_fg_active`'s light text on a light background,
            // "almost indistinguishable" per UAT). See [`row_hover`]:
            // `tab_active_bg` is this
            // palette's own "elevated/currently-relevant surface" role.
            theme.table_hover = row_hover(&self.color);
            // The column headers. The upstream dark theme has them at 2.3:1.
            theme.table_head = self.color.header_bg;
            theme.table_head_foreground = self.color.header_fg;
        }
        // T-5.2.1 (post-UAT, hover suppression): the real, configured
        // hover color to restore whenever `unsuppress_row_hover` is next
        // called -- tracked separately from `Theme::table_hover` itself,
        // which `suppress_row_hover` may currently be overriding with
        // `HOVER_SUPPRESSED_COLOR`. Re-applies the override immediately
        // if suppression was already active, so a theme hot-reload
        // (T-4.1.5) mid-suppression doesn't make hover flash visible
        // again for one frame.
        let real_table_hover = row_hover(&self.color);
        if cx.has_global::<HoverSuppression>() {
            let suppressed = cx.global::<HoverSuppression>().suppressed;
            cx.global_mut::<HoverSuppression>().real_table_hover = real_table_hover;
            if suppressed && cx.has_global::<Theme>() {
                Theme::global_mut(cx).table_hover = HOVER_SUPPRESSED_COLOR;
            }
        } else {
            cx.set_global(HoverSuppression {
                real_table_hover,
                suppressed: false,
            });
        }
        cx.set_global(self);
    }

    /// Reads the currently installed palette. Panics if [`Self::install`]
    /// was never called -- every window-open path installs one before
    /// building any view (see `duet-ui`'s `theme_controller` module), so a
    /// missing global here is a startup-ordering bug, not a runtime
    /// condition to recover from.
    pub fn current(cx: &App) -> &TokenPalette {
        cx.global::<TokenPalette>()
    }
}

/// Suppresses every file table's row-hover highlight (`gpui_component`'s
/// own `Table` row renderer, `table_hover` -- see [`TokenPalette::install`]'s
/// own doc comment) until the next [`unsuppress_row_hover`] call.
///
/// T-5.2.1 UAT: a row the mouse happened to be resting on -- typically
/// because it was the row most recently clicked -- kept showing the gray
/// hover background indefinitely, confusingly independent of wherever the
/// keyboard cursor had since moved to, since GPUI's hover pseudo-state is
/// purely real-mouse-position-driven and gets re-evaluated every frame
/// regardless of keyboard state. `gpui_component`'s own `Table` widget
/// applies its hover style from inside its own row-rendering code (not
/// something `duet-ui`'s delegate can intercept per-row -- confirmed by
/// reading `gpui-component-0.5.1/src/table/state.rs`), so the only lever
/// available is this crate's own facade over the *global* `table_hover`
/// color: swapping it to fully transparent makes hover paint nothing at
/// all, everywhere, until it's restored.
///
/// Callers: `duet-ui`'s file table calls this on every keyboard-driven
/// row action (a `capture_key_down` listener on its own render root, so
/// it sees every keystroke unconditionally, not just the ones it happens
/// to also bind an action to) and calls `unsuppress_row_hover` back on
/// the next real mouse-move over the table -- hover feedback returns the
/// instant the mouse is genuinely back in use.
pub fn suppress_row_hover(cx: &mut App) {
    if !cx.has_global::<HoverSuppression>() || cx.global::<HoverSuppression>().suppressed {
        return;
    }
    cx.global_mut::<HoverSuppression>().suppressed = true;
    if cx.has_global::<Theme>() {
        Theme::global_mut(cx).table_hover = HOVER_SUPPRESSED_COLOR;
    }
}

/// Restores the real, configured row-hover color -- see
/// [`suppress_row_hover`]'s own doc comment.
pub fn unsuppress_row_hover(cx: &mut App) {
    if !cx.has_global::<HoverSuppression>() || !cx.global::<HoverSuppression>().suppressed {
        return;
    }
    let real = cx.global::<HoverSuppression>().real_table_hover;
    cx.global_mut::<HoverSuppression>().suppressed = false;
    if cx.has_global::<Theme>() {
        Theme::global_mut(cx).table_hover = real;
    }
}

/// `true` while row hover is suppressed -- introspection for tests
/// (asserting the effect of [`suppress_row_hover`]/[`unsuppress_row_hover`]
/// without needing a real rendered table/mouse hitbox), and a reasonable
/// thing for a caller to check regardless. `false` before
/// [`TokenPalette::install`] has ever run (nothing to suppress yet).
pub fn row_hover_suppressed(cx: &App) -> bool {
    cx.try_global::<HoverSuppression>()
        .is_some_and(|s| s.suppressed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_dark_matches_config_schema_worked_example() {
        let palette = TokenPalette::built_in(ThemeMode::Dark);
        // Round-trip a known token through the same hex parser used for
        // overrides, and confirm the built-in matches it exactly.
        assert_eq!(
            palette.color.accent,
            parse_hex("#89b4fa").expect("valid hex")
        );
        assert_eq!(palette.spacing.md, px(8.));
    }

    /// WCAG 2 contrast ratio between two colours.
    fn contrast(a: Hsla, b: Hsla) -> f32 {
        fn luminance(c: Hsla) -> f32 {
            let rgb = c.to_rgb();
            let lin = |x: f32| {
                if x <= 0.039_28 {
                    x / 12.92
                } else {
                    ((x + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * lin(rgb.r) + 0.7152 * lin(rgb.g) + 0.0722 * lin(rgb.b)
        }
        let (la, lb) = (luminance(a), luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    #[test]
    fn warning_text_is_readable_in_both_built_in_themes() {
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let color = TokenPalette::built_in(mode).color;
            for bg in [color.panel_bg_active, color.dialog_bg] {
                let ratio = contrast(color.warning_fg, bg);
                assert!(ratio >= 4.5, "{mode:?}: warning_fg is {ratio:.2}:1");
            }
        }
    }

    /// The icon and the border of a notification are what tells it apart and
    /// where it ends: WCAG 2.2 SC 1.4.11 asks for 3:1, against its own
    /// background and against the panels it is drawn over.
    #[test]
    fn notifications_stand_out_in_both_built_in_themes() {
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let c = TokenPalette::built_in(mode).color;
            for (what, icon) in [
                ("info", c.info),
                ("success", c.success),
                ("warning_fg", c.warning_fg),
                ("error", c.error),
            ] {
                let ratio = contrast(icon, c.dialog_bg);
                assert!(ratio >= 3., "{mode:?}: {what} is {ratio:.2}:1");
            }
            for bg in [c.dialog_bg, c.panel_bg_active, c.panel_bg_inactive] {
                let ratio = contrast(c.panel_fg_inactive, bg);
                assert!(ratio >= 3., "{mode:?}: the border is {ratio:.2}:1");
            }
        }
    }

    /// FR-NAV-02: the inactive panel's cursor frame is a non-text
    /// indicator, so WCAG 2.2 SC 1.4.11 asks for 3:1 against whatever it
    /// can sit on: either panel background (the active panel loses focus
    /// without repainting first), a selected row, and a hovered row
    /// (see `row_hover`).
    #[test]
    fn inactive_cursor_frame_is_visible_in_both_built_in_themes() {
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let color = TokenPalette::built_in(mode).color;
            for (name, bg) in [
                ("panel_bg_active", color.panel_bg_active),
                ("panel_bg_inactive", color.panel_bg_inactive),
                ("selection_bg", color.selection_bg),
                ("a hovered row", row_hover(&color)),
            ] {
                let ratio = contrast(color.cursor_inactive, bg);
                assert!(
                    ratio >= 3.0,
                    "{mode:?}: cursor_inactive on {name} is {ratio:.2}:1"
                );
            }
        }
    }

    /// The operation manager's progress bars (FR-OPS-03) are a track and a
    /// fill inside a 1 px frame in `statusbar_fg`. The frame must stand
    /// out (WCAG 1.4.11, 3:1) on a plain row (`dialog_bg`) and on the
    /// selected row (`selection_bg`), where track and fill alone do not
    /// in the light theme; inside the frame, the fill must stand out
    /// against the track.
    #[test]
    fn progress_bar_stands_out_on_a_row_and_a_selected_row() {
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let color = TokenPalette::built_in(mode).color;
            for (what, bg) in [
                ("dialog_bg", color.dialog_bg),
                ("selection_bg", color.selection_bg),
            ] {
                let ratio = contrast(color.statusbar_fg, bg);
                assert!(
                    ratio >= 3.0,
                    "{mode:?}: bar frame on {what} is {ratio:.2}:1"
                );
            }
            let ratio = contrast(color.progress_bar, color.progress_track);
            assert!(ratio >= 3.0, "{mode:?}: fill on track is {ratio:.2}:1");
        }
    }

    /// Text pairs the panels and the drive menu (T-6.1.14) draw: WCAG AA
    /// (4.5:1) in both built-in themes, under the mouse too, and a control outline in
    /// `panel_fg_inactive` at 3:1 (SC 1.4.11).
    #[test]
    fn header_cursor_and_secondary_text_reach_aa_in_both_built_in_themes() {
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let color = TokenPalette::built_in(mode).color;
            for (what, fg, bg) in [
                ("header_fg on header_bg", color.header_fg, color.header_bg),
                // The rows of the cursor and marked ones keep their fill
                // under the mouse, and their small text has the same colour.
                ("cursor_fg on cursor_bg", color.cursor_fg, color.cursor_bg),
                (
                    "selection_fg on selection_bg",
                    color.selection_fg,
                    color.selection_bg,
                ),
                (
                    "accent on panel_bg_active",
                    color.accent,
                    color.panel_bg_active,
                ),
                ("accent on statusbar_bg", color.accent, color.statusbar_bg),
                (
                    "panel_fg_inactive on panel_bg_active",
                    color.panel_fg_inactive,
                    color.panel_bg_active,
                ),
                (
                    "panel_fg_active on panel_bg_active",
                    color.panel_fg_active,
                    color.panel_bg_active,
                ),
                (
                    "panel_fg_active on tab_active_bg (hover: switches, path)",
                    color.panel_fg_active,
                    color.tab_active_bg,
                ),
                (
                    "panel_fg_active on a hovered row",
                    color.panel_fg_active,
                    row_hover(&color),
                ),
            ] {
                let ratio = contrast(fg, bg);
                assert!(ratio >= 4.5, "{mode:?}: {what} is {ratio:.2}:1");
            }
            // Not to be taken for each other.
            let ratio = contrast(row_hover(&color), color.selection_bg);
            assert!(
                ratio >= 1.3,
                "{mode:?}: hovered and marked are {ratio:.2}:1"
            );
        }
    }

    #[test]
    fn apply_overrides_replaces_only_named_tokens() {
        let mut palette = TokenPalette::built_in(ThemeMode::Dark);
        let original_border = palette.color.border_default;

        let mut color = HashMap::new();
        color.insert("accent".to_string(), "#ff00ff".to_string());
        palette.apply_overrides(&color, &HashMap::new(), &HashMap::new());

        assert_eq!(
            palette.color.accent,
            parse_hex("#ff00ff").expect("valid hex")
        );
        assert_eq!(
            palette.color.border_default, original_border,
            "un-overridden tokens must keep their built-in value"
        );
    }

    /// A theme file older than `cursor_inactive` that sets its own
    /// `cursor_bg` frames the inactive cursor in that colour; one that
    /// sets both keeps its own `cursor_inactive`.
    #[test]
    fn cursor_inactive_defaults_to_the_themes_own_cursor_bg() {
        let mut palette = TokenPalette::built_in(ThemeMode::Dark);
        let mut color = HashMap::new();
        color.insert("cursor_bg".to_string(), "#ff8800".to_string());
        palette.apply_overrides(&color, &HashMap::new(), &HashMap::new());
        assert_eq!(palette.color.cursor_inactive, parse_hex("#ff8800").unwrap());

        let mut palette = TokenPalette::built_in(ThemeMode::Dark);
        color.insert("cursor_inactive".to_string(), "#00ff00".to_string());
        palette.apply_overrides(&color, &HashMap::new(), &HashMap::new());
        assert_eq!(palette.color.cursor_inactive, parse_hex("#00ff00").unwrap());

        let mut palette = TokenPalette::built_in(ThemeMode::Dark);
        let built_in = palette.color.cursor_inactive;
        palette.apply_overrides(&HashMap::new(), &HashMap::new(), &HashMap::new());
        assert_eq!(palette.color.cursor_inactive, built_in);
    }

    #[test]
    fn apply_overrides_ignores_malformed_hex_without_panicking() {
        let mut palette = TokenPalette::built_in(ThemeMode::Light);
        let original = palette.color.accent;

        let mut color = HashMap::new();
        color.insert("accent".to_string(), "not-a-color".to_string());
        palette.apply_overrides(&color, &HashMap::new(), &HashMap::new());

        assert_eq!(palette.color.accent, original);
    }

    #[test]
    fn dark_and_light_built_ins_differ() {
        let dark = TokenPalette::built_in(ThemeMode::Dark);
        let light = TokenPalette::built_in(ThemeMode::Light);
        assert_ne!(dark.color.panel_bg_active, light.color.panel_bg_active);
        assert_ne!(dark.color.panel_fg_active, light.color.panel_fg_active);
    }

    /// The toolkit's own dark theme draws them at 2.3:1.
    #[gpui::test]
    fn the_column_headers_have_the_header_tokens(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::init(cx);
            for mode in [ThemeMode::Dark, ThemeMode::Light] {
                let palette = TokenPalette::built_in(mode);
                palette.install(cx);
                let theme = Theme::global(cx);
                assert_eq!(theme.table_head, palette.color.header_bg);
                assert_eq!(theme.table_head_foreground, palette.color.header_fg);
            }
        });
    }

    // -- T-5.2.1 (post-UAT): row-hover suppression -------------------------

    #[gpui::test]
    fn suppress_row_hover_makes_table_hover_fully_transparent(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::init(cx);
            TokenPalette::built_in(ThemeMode::Dark).install(cx);
            let before = Theme::global(cx).table_hover;
            assert_ne!(
                before.a, 0.,
                "the built-in theme's own configured hover color must not already be transparent"
            );

            suppress_row_hover(cx);
            assert!(row_hover_suppressed(cx));
            assert_eq!(Theme::global(cx).table_hover.a, 0.);
        });
    }

    #[gpui::test]
    fn unsuppress_row_hover_restores_the_real_configured_color(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::init(cx);
            TokenPalette::built_in(ThemeMode::Dark).install(cx);
            let real = Theme::global(cx).table_hover;

            suppress_row_hover(cx);
            unsuppress_row_hover(cx);

            assert!(!row_hover_suppressed(cx));
            assert_eq!(Theme::global(cx).table_hover, real);
        });
    }

    #[gpui::test]
    fn suppress_and_unsuppress_are_idempotent(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::init(cx);
            TokenPalette::built_in(ThemeMode::Dark).install(cx);

            // Calling either twice in a row must not panic or corrupt the
            // "real" color it would eventually restore.
            suppress_row_hover(cx);
            suppress_row_hover(cx);
            assert_eq!(Theme::global(cx).table_hover.a, 0.);

            unsuppress_row_hover(cx);
            unsuppress_row_hover(cx);
            assert!(!row_hover_suppressed(cx));
        });
    }

    #[gpui::test]
    fn reinstalling_the_theme_while_suppressed_keeps_it_suppressed_with_the_new_color(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            crate::init(cx);
            TokenPalette::built_in(ThemeMode::Dark).install(cx);
            suppress_row_hover(cx);
            assert_eq!(Theme::global(cx).table_hover.a, 0.);

            // T-4.1.5's hot reload: a different theme installs while
            // suppression is still active.
            let light = TokenPalette::built_in(ThemeMode::Light);
            let light_hover = row_hover(&light.color);
            light.install(cx);

            assert!(
                row_hover_suppressed(cx),
                "a theme swap must not silently clear suppression"
            );
            assert_eq!(
                Theme::global(cx).table_hover.a,
                0.,
                "hover must stay invisible through the swap, not flash the new theme's color"
            );

            unsuppress_row_hover(cx);
            assert_eq!(
                Theme::global(cx).table_hover,
                light_hover,
                "unsuppressing after a swap must restore the *new* theme's color, not the stale one"
            );
        });
    }
}

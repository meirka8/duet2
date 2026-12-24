// SPDX-License-Identifier: MIT
//! The icons `gpui-component` draws by name and does not bring along: an
//! application without an [`AssetSource`] shows nothing in their place.
//! Here are all those its widgets draw, drawn for Duet (none is copied from
//! another icon set).

use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};

/// The icons, for `Application::with_assets`.
pub struct Assets;

macro_rules! icon {
    ($name:literal, $shapes:literal) => {
        (
            concat!("icons/", $name, ".svg"),
            concat!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" "#,
                r#"fill="none" stroke="black" stroke-width="2" stroke-linecap="round" "#,
                r#"stroke-linejoin="round">"#,
                $shapes,
                "</svg>"
            ),
        )
    };
}

const ICONS: &[(&str, &str)] = &[
    icon!("arrow-left", r#"<path d="M20 12H5M11 6l-6 6 6 6"/>"#),
    icon!("arrow-right", r#"<path d="M4 12h15M13 6l6 6-6 6"/>"#),
    icon!(
        "asterisk",
        r#"<path d="M12 5v14M6 8.5l12 7M18 8.5l-12 7"/>"#
    ),
    icon!(
        "calendar",
        r#"<path d="M4 6h16v14H4zM4 10h16M8 3v5M16 3v5"/>"#
    ),
    icon!(
        "case-sensitive",
        r#"<path d="M3 18l4.5-12L12 18M4.6 14h5.8M20 11v7"/><circle cx="17" cy="14.5" r="3"/>"#
    ),
    icon!("check", r#"<path d="M5 12.5l5 5 9-11"/>"#),
    icon!("chevron-down", r#"<path d="M6 9l6 6 6-6"/>"#),
    icon!("chevron-left", r#"<path d="M15 6l-6 6 6 6"/>"#),
    icon!("chevron-right", r#"<path d="M9 6l6 6-6 6"/>"#),
    icon!("chevron-up", r#"<path d="M6 15l6-6 6 6"/>"#),
    icon!(
        "chevrons-up-down",
        r#"<path d="M7 9l5-5 5 5M7 15l5 5 5-5"/>"#
    ),
    icon!(
        "circle-check",
        r#"<circle cx="12" cy="12" r="9"/><path d="M8 12.5l3 3 5-6"/>"#
    ),
    icon!(
        "circle-x",
        r#"<circle cx="12" cy="12" r="9"/><path d="M9 9l6 6M15 9l-6 6"/>"#
    ),
    icon!("close", r#"<path d="M6 6l12 12M18 6L6 18"/>"#),
    icon!("copy", r#"<path d="M9 9h11v11H9zM5 15H4V4h11v1"/>"#),
    icon!("ellipsis", r#"<path d="M5 12v.01M12 12v.01M19 12v.01"/>"#),
    icon!(
        "external-link",
        r#"<path d="M10 5H4v15h15v-6M14 4h6v6M20 4L11 13"/>"#
    ),
    icon!(
        "eye",
        r#"<path d="M2 12q10-13 20 0q-10 13-20 0z"/><circle cx="12" cy="12" r="3"/>"#
    ),
    icon!(
        "inbox",
        r#"<path d="M3 13l3-8h12l3 8v6H3zM3 13h5l2 3h4l2-3h5"/>"#
    ),
    icon!(
        "info",
        r#"<circle cx="12" cy="12" r="9"/><path d="M12 11v5M12 8v.01"/>"#
    ),
    icon!(
        "inspector",
        r#"<path d="M20 9V4H4v16h5M12 12l8 3-4 1-1 4z"/>"#
    ),
    icon!(
        "loader",
        r#"<path d="M12 3v4M12 17v4M3 12h4M17 12h4M5.6 5.6l2.9 2.9M15.5 15.5l2.9 2.9M5.6 18.4l2.9-2.9M15.5 8.5l2.9-2.9"/>"#
    ),
    icon!(
        "maximize",
        r#"<path d="M4 9V4h5M15 4h5v5M20 15v5h-5M9 20H4v-5"/>"#
    ),
    icon!(
        "minimize",
        r#"<path d="M9 4v5H4M20 9h-5V4M15 20v-5h5M4 15h5v5"/>"#
    ),
    icon!("minus", r#"<path d="M5 12h14"/>"#),
    icon!("panel-bottom", r#"<path d="M4 4h16v16H4zM4 15h16"/>"#),
    icon!(
        "panel-bottom-open",
        r#"<path d="M4 4h16v16H4zM4 15h16M9 11l3-3 3 3"/>"#
    ),
    icon!("panel-left", r#"<path d="M4 4h16v16H4zM9 4v16"/>"#),
    icon!(
        "panel-left-close",
        r#"<path d="M4 4h16v16H4zM9 4v16M16 9l-3 3 3 3"/>"#
    ),
    icon!(
        "panel-left-open",
        r#"<path d="M4 4h16v16H4zM9 4v16M13 9l3 3-3 3"/>"#
    ),
    icon!("panel-right", r#"<path d="M4 4h16v16H4zM15 4v16"/>"#),
    icon!(
        "panel-right-close",
        r#"<path d="M4 4h16v16H4zM15 4v16M8 9l3 3-3 3"/>"#
    ),
    icon!(
        "panel-right-open",
        r#"<path d="M4 4h16v16H4zM15 4v16M11 9l-3 3 3 3"/>"#
    ),
    icon!("plus", r#"<path d="M12 5v14M5 12h14"/>"#),
    icon!(
        "replace",
        r#"<path d="M4 4h7v7H4zM13 13h7v7h-7zM15 6h4v4M9 18H5v-4"/>"#
    ),
    icon!("resize-corner", r#"<path d="M20 11l-9 9M20 17l-3 3"/>"#),
    icon!(
        "search",
        r#"<circle cx="10.5" cy="10.5" r="6.5"/><path d="M15.5 15.5L21 21"/>"#
    ),
    icon!("sort-ascending", r#"<path d="M12 19V5M6 11l6-6 6 6"/>"#),
    icon!("sort-descending", r#"<path d="M12 5v14M6 13l6 6 6-6"/>"#),
    icon!(
        "triangle-alert",
        r#"<path d="M12 4L2.5 20h19zM12 10v4M12 17v.01"/>"#
    ),
    icon!(
        "undo-2",
        r#"<path d="M9 5L4 10l5 5M4 10h10a5 5 0 0 1 0 10h-3"/>"#
    ),
    icon!(
        "user",
        r#"<circle cx="12" cy="8" r="4"/><path d="M4 21q0-7 8-7t8 7"/>"#
    ),
    icon!("window-close", r#"<path d="M6 6l12 12M18 6L6 18"/>"#),
    icon!("window-maximize", r#"<path d="M5 5h14v14H5z"/>"#),
    icon!("window-minimize", r#"<path d="M5 12h14"/>"#),
    icon!(
        "window-restore",
        r#"<path d="M4 9h11v11H4zM9 9V4h11v11h-5"/>"#
    ),
];

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        let icon = ICONS.iter().find(|(name, _)| *name == path);
        Ok(icon.map(|(_, svg)| Cow::Borrowed(svg.as_bytes())))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let under = ICONS.iter().filter(|(name, _)| name.starts_with(path));
        Ok(under.map(|(name, _)| (*name).into()).collect())
    }
}

#[cfg(test)]
mod tests {
    use gpui_component::{IconName, IconNamed as _};

    use super::*;

    /// Every icon the widgets of `gpui-component` 0.5.1 draw. The list is
    /// `grep -rhoE 'IconName::[A-Za-z0-9]+' src | sort -u` in its source,
    /// `icon.rs` left out: look again when its version changes.
    #[test]
    fn every_icon_gpui_component_draws_is_here() {
        assert_eq!(gpui_component_version(), "0.5.1", "look for new icons");
        for name in [
            IconName::ArrowLeft,
            IconName::ArrowRight,
            IconName::Asterisk,
            IconName::Calendar,
            IconName::CaseSensitive,
            IconName::Check,
            IconName::ChevronDown,
            IconName::ChevronLeft,
            IconName::ChevronRight,
            IconName::ChevronUp,
            IconName::ChevronsUpDown,
            IconName::CircleCheck,
            IconName::CircleX,
            IconName::Close,
            IconName::Copy,
            IconName::Ellipsis,
            IconName::ExternalLink,
            IconName::Eye,
            IconName::Inbox,
            IconName::Info,
            IconName::Inspector,
            IconName::Loader,
            IconName::Maximize,
            IconName::Minimize,
            IconName::Minus,
            IconName::PanelBottom,
            IconName::PanelBottomOpen,
            IconName::PanelLeft,
            IconName::PanelLeftClose,
            IconName::PanelLeftOpen,
            IconName::PanelRight,
            IconName::PanelRightClose,
            IconName::PanelRightOpen,
            IconName::Plus,
            IconName::Replace,
            IconName::ResizeCorner,
            IconName::Search,
            IconName::SortAscending,
            IconName::SortDescending,
            IconName::TriangleAlert,
            IconName::Undo2,
            IconName::User,
            IconName::WindowClose,
            IconName::WindowMaximize,
            IconName::WindowMinimize,
            IconName::WindowRestore,
        ] {
            let path = name.path();
            let svg = Assets.load(&path).unwrap();
            assert!(svg.is_some(), "{path} is missing");
        }
    }

    fn gpui_component_version() -> String {
        let lock = include_str!("../../../Cargo.lock");
        let (_, after) = lock
            .split_once("name = \"gpui-component\"\nversion = \"")
            .unwrap();
        after.split('"').next().unwrap().to_string()
    }

    /// The renderer takes every one, and each shows something.
    #[test]
    fn every_icon_can_be_drawn() {
        for (name, svg) in ICONS {
            let tree = resvg::usvg::Tree::from_str(svg, &resvg::usvg::Options::default())
                .unwrap_or_else(|err| panic!("{name}: {err}"));
            let mut pixels = resvg::tiny_skia::Pixmap::new(24, 24).unwrap();
            resvg::render(&tree, Default::default(), &mut pixels.as_mut());
            let drawn = pixels.pixels().iter().filter(|p| p.alpha() > 128).count();
            assert!(drawn > 8, "{name} is blank: {drawn}");
        }
    }
}

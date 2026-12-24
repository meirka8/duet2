// SPDX-License-Identifier: MIT
//! The icons `gpui-component` draws by name and does not bring along: an
//! application without an [`AssetSource`] shows nothing in their place.
//! Here are those of notifications, drawn for Duet.

use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};

/// The icons, for `Application::with_assets`.
pub struct Assets;

const ICONS: &[(&str, &str)] = &[
    ("icons/info.svg", INFO),
    ("icons/circle-check.svg", CHECK),
    ("icons/triangle-alert.svg", ALERT),
    ("icons/circle-x.svg", CROSS),
    ("icons/close.svg", CLOSE),
];

macro_rules! icon {
    ($shapes:literal) => {
        concat!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" "#,
            r#"fill="none" stroke="black" stroke-width="2" stroke-linecap="round" "#,
            r#"stroke-linejoin="round">"#,
            $shapes,
            "</svg>"
        )
    };
}

const INFO: &str = icon!(r#"<circle cx="12" cy="12" r="9"/><path d="M12 11v5M12 8v.01"/>"#);
const CHECK: &str = icon!(r#"<circle cx="12" cy="12" r="9"/><path d="M8 12.5l3 3 5-6"/>"#);
const ALERT: &str = icon!(r#"<path d="M12 4L2.5 20h19zM12 10v4M12 17v.01"/>"#);
const CROSS: &str = icon!(r#"<circle cx="12" cy="12" r="9"/><path d="M9 9l6 6M15 9l-6 6"/>"#);
const CLOSE: &str = icon!(r#"<path d="M6 6l12 12M18 6L6 18"/>"#);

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

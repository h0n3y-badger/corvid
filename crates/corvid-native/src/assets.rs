//! Embedded assets: Lucide icons (ISC, see assets/icons/LICENSE).
// SPDX-License-Identifier: MIT

use gpui::{AssetSource, SharedString};
use std::borrow::Cow;

include!(concat!(env!("OUT_DIR"), "/icons.rs"));

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        Ok(ICONS.iter().find(|(p, _)| *p == path).map(|(_, b)| Cow::Borrowed(*b)))
    }
    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        Ok(ICONS.iter().filter(|(p, _)| p.starts_with(path)).map(|(p, _)| SharedString::from(*p)).collect())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_icon_constant_exists() {
        for p in crate::icons::ALL {
            assert!(super::ICONS.iter().any(|(x, _)| x == p), "missing icon {p}");
        }
    }
}

//! Asset source: the default component icons plus the few Lucide icons the
//! voice UI needs (only the selected SVGs are embedded).

use std::borrow::Cow;

use gpui_kit::{AssetSource, Result, SharedString};

gpui_kit::assets::icon_assets!(
    pub ExtraIcons,
    [
        Pencil,
        MicOff,
        Headphones,
        HeadphoneOff,
        ScreenShare,
        ScreenShareOff,
        PhoneOff,
        Link,
        MessageSquare,
        Volume2,
        SignalHigh,
        SignalMedium,
        SignalLow,
        SignalZero,
        Users,
        Send,
        PictureInPicture2,
        SquareArrowDownLeft,
        AppWindow,
        Monitor,
        LogOut,
        Pin,
        PinOff,
        Maximize2,
        Minimize2,
        TriangleAlert,
        Copy,
        LayoutGrid,
        SlidersHorizontal,
        VolumeX,
        RefreshCw,
        ChartNoAxesColumn,
        Info,
        Check,
        UserPlus
    ]
);

pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

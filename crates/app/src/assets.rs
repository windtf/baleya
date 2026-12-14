//! Icons: gpui-kit's default component icons plus the Lucide icons Baleya
//! uses. Only the listed icons are embedded in the binary.

use gpui_kit::assets::icon_assets;
use gpui_kit::{AssetSource, SharedString};
use std::borrow::Cow;

icon_assets!(
    ExtraIcons,
    [
        ArrowLeft,
        Blocks,
        Check,
        CloudUpload,
        Compass,
        Download,
        ExternalLink,
        FileUp,
        FolderOpen,
        Gamepad2,
        Globe,
        Info,
        Mail,
        Moon,
        Play,
        Plus,
        RefreshCw,
        Search,
        Server,
        Skull,
        Square,
        Sun,
        SunMoon,
        Terminal,
        Trash,
        Users,
        X,
    ]
);

pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        let mut all = ExtraIcons.list(path)?;
        all.extend(gpui_kit::assets::Assets.list(path)?);
        Ok(all)
    }
}

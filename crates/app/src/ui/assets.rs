//! Icons: gpui-kit's default component icons plus the Lucide icons Baleya
//! uses, and Baleya's own logo. Only the listed icons are embedded in the
//! binary.

use gpui_kit::assets::icon_assets;
use gpui_kit::{AssetSource, SharedString};
use std::borrow::Cow;

icon_assets!(
    ExtraIcons,
    [
        ArrowLeft,
        Blocks,
        BookOpen,
        Check,
        Clock,
        CloudUpload,
        Compass,
        Copy,
        Cpu,
        Download,
        ExternalLink,
        FileUp,
        FolderOpen,
        Gamepad2,
        Globe,
        Info,
        LogOut,
        Mail,
        MemoryStick,
        Moon,
        Play,
        Plus,
        RefreshCw,
        Search,
        Server,
        Settings,
        Skull,
        Square,
        Sun,
        SunMoon,
        Terminal,
        Trash,
        Users,
        Wifi,
        X,
    ]
);

/// The lines of Baleya's logo (`assets/logo.svg`), drawn in the text color.
pub const LOGO_LINES: &str = "baleya/logo-lines.svg";
/// The logo's teal accent.
pub const LOGO_ACCENT: &str = "baleya/logo-accent.svg";
/// The picture for a server with none of its own: Minecraft's own default
/// server icon, from the game's `textures/misc/unknown_server.png`.
pub const SERVER_DEFAULT: &str = "baleya/unknown_server.png";
/// The accent's color.
pub const LOGO_TEAL: u32 = 0x33CCCC;

/// Baleya's own pictures, by path.
const OWN: &[(&str, &[u8])] = &[
    (LOGO_LINES, include_bytes!("../../assets/logo-lines.svg")),
    (LOGO_ACCENT, include_bytes!("../../assets/logo-accent.svg")),
    (
        SERVER_DEFAULT,
        include_bytes!("../../assets/unknown_server.png"),
    ),
];

/// The window icon: the PNG Windows and macOS also use, at 256 pixels.
pub const ICON_PNG: &[u8] = include_bytes!("../../assets/icon.png");

pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        if let Some((_, bytes)) = OWN.iter().find(|(name, _)| *name == path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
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

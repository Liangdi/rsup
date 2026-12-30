mod cli;
mod core;
mod i18n;
mod ui;

// The icons the UI asks for that the component bundle does not carry, `X` and `Eraser` among
// them: an icon served by nothing is drawn as nothing at all, with no sign that it is missing.
gpui_kit::assets::icon_assets!(PageIcons, [Eraser, KeyRound, ListTree, Package, Trash, X]);

/// The icons of the pages: those few, then the component's own.
struct AppAssets;

impl gpui_kit::AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        if let Some(bytes) = PageIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<gpui_kit::SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(PageIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

fn main() -> std::process::ExitCode {
    // The language the interface speaks, before anything is drawn in it.
    i18n::init();
    // `args()` panics on a non-UTF-8 argument; a path on Unix need not be UTF-8.
    let args: Vec<String> = std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    match cli::parse(&args[1..]) {
        Ok(Some(command)) => cli::run(command),
        Ok(None) => {
            gpui_kit::application().with_assets(AppAssets).run(|cx| {
                gpui_kit::init(cx);
                #[cfg(target_os = "macos")]
                show_dock_icon();
                ui::open(cx);
            });
            std::process::ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("{message}\n\n{}", cli::usage());
            std::process::ExitCode::from(2)
        }
    }
}

/// macOS takes an app's icon from its bundle, so an executable run on its own has none.
#[cfg(target_os = "macos")]
fn show_dock_icon() {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let data = NSData::with_bytes(include_bytes!("../assets/icon.icns"));
    if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
        unsafe { NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&image)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{
        AssetSource as _,
        assets::{Assets, IconName},
    };

    /// An icon the bundle does not carry is drawn as nothing at all, so the app brings its own.
    #[test]
    fn the_icons_the_bundle_does_not_carry_are_the_app_s_own() {
        for icon in [
            IconName::Eraser,
            IconName::KeyRound,
            IconName::ListTree,
            IconName::Package,
            IconName::Trash,
            IconName::X,
        ] {
            let path = icon.path();
            assert!(
                Assets.load(&path).is_err(),
                "{path} is in the component bundle already, and need not be embedded again"
            );
            assert!(
                AppAssets.load(&path).unwrap().is_some(),
                "{path} is asked for by the UI but served by nothing"
            );
        }
    }
}

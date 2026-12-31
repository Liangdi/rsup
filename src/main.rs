mod cli;
mod core;
mod i18n;
mod ui;

fn main() -> std::process::ExitCode {
    // The language the interface speaks, before anything is drawn in it.
    i18n::init();
    // `args()` panics on a non-UTF-8 argument; a path on Unix need not be UTF-8, so the
    // arguments stay as the operating system gave them until the parser has looked at them.
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    match cli::parse(&args) {
        Ok(Some(command)) => cli::run(command),
        Ok(None) => {
            ui::launch(None);
            std::process::ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("{message}\n\n{}", cli::usage());
            std::process::ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{
        AssetSource as _,
        assets::{Assets, IconName},
    };

    use crate::ui::AppAssets;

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

//! Embeds the icon in the Windows executable.

use embed_resource::CompilationResult;

fn main() {
    println!("cargo:rerun-if-changed=rsup.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    match embed_resource::compile("rsup.rc", embed_resource::NONE) {
        CompilationResult::NotAttempted(why) => {
            println!(
                "cargo:warning={why}; the executable has no icon. Put llvm-rc on the PATH or point RC at it"
            );
        }
        CompilationResult::Failed(err) => panic!("failed to embed the icon: {err}"),
        CompilationResult::NotWindows | CompilationResult::Ok => {}
    }
}

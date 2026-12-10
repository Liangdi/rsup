dev:
    cargo run

build:
    cargo build

release:
    cargo build --release

# Bump the version, changelog, commit, tag, push and publish to crates.io (see release.toml).
release-patch:
    cargo release patch --execute

release-minor:
    cargo release minor --execute

release-major:
    cargo release major --execute

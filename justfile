alias b := build

build:
    rustup target add aarch64-unknown-linux-musl
    cargo zigbuild --release --locked --target aarch64-unknown-linux-musl

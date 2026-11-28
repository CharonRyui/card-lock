build-ascend:
    rustup target add aarch64-unknown-linux-musl
    CARD_LOCK_DEFAULT_VISIBLE_DEVICES_ENV=ASCEND_RT_VISIBLE_DEVICES cargo zigbuild --release --locked --target aarch64-unknown-linux-musl
    @echo -e "Built with default visible devices env: ASCEND_RT_VISIBLE_DEVICES\nNote: card-lock.socket can use HwHiAiUser as group"
build-nvidia:
    rustup target add x86_64-unknown-linux-musl
    CARD_LOCK_DEFAULT_VISIBLE_DEVICES_ENV=CUDA_VISIBLE_DEVICES cargo zigbuild --release --locked --target aarch64-unknown-linux-musl
    @echo -e "Built with default visible devices env: CUDA_VISIBLE_DEVICES\nNote: remember to create a group for card-lock.socket to use"

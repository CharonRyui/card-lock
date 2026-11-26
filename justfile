build-ascend:
    rustup target add aarch64-unknown-linux-musl
    CARD_LOCK_DEFAULT_VISIBLE_DEVICES_ENV=ASCEND_RT_VISIBLE_DEVICES cargo zigbuild --release --locked --target aarch64-unknown-linux-musl
    @echo -e "Built with default visible devices env: ASCEND_RT_VISIBLE_DEVICES\Note: card-lock.socket can use HwHiAiUser as group"

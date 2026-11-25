# npu-lock

昇腾 NPU 的单机协作锁。同一个 Rust 二进制提供 `run`、`status` 和管理员 `purge`；systemd 按需启动 root daemon。daemon 只登记和分配，**不执行用户命令**；命令由提交账号的 systemd 用户管理器启动。工具不会修改设备可见性，`FREE` 只表示没有登记的占卡任务，不代表卡上一定没有进程。

## 部署

目标机需要 Linux、systemd **249+**（不依赖 `ExitType=cgroup`）和可用的 systemd 用户管理器。cgroup v1 要求目标系统仍启用 legacy 层级；上游 systemd 258 已移除 cgroup v1 支持。先检查 `systemctl --version`，并在目标机验收。

ARM64 构建机需要 Rust 1.85+、Zig 和 `cargo-zigbuild`。直接从 Cargo 交叉编译，生成静态链接的 Linux ARM64 二进制：

```bash
cargo install cargo-zigbuild --locked  # 已安装可跳过
rustup target add aarch64-unknown-linux-musl
cargo zigbuild --release --locked --target aarch64-unknown-linux-musl
```

把 `target/aarch64-unknown-linux-musl/release/npu-lock` 和 `deploy/` 复制到目标机，再执行：

```bash
getent group npu-lock >/dev/null || sudo groupadd --system npu-lock
sudo install -o root -g root -m 0755 ./npu-lock /usr/local/bin/npu-lock
sudo install -o root -g root -m 0644 deploy/npu-lock.{socket,service} /etc/systemd/system/
sudo install -o root -g root -m 0644 deploy/npu-lock.conf /etc/npu-lock.conf
sudoedit /etc/npu-lock.conf  # NPU_LOCK_DEVICES 改成实际纳管卡号
sudo usermod -aG npu-lock <提交账号>
sudo systemctl daemon-reload
sudo systemctl enable --now npu-lock.socket
```

加入组后需重新登录，并确保该**账号的 systemd 用户管理器**也获得了新组权限。已有用户管理器可能需要在该账号没有任务时由管理员重启。用普通账号执行 `systemctl --user show -p Version --value`、`npu-lock status` 验证。如果 SSH 未启动用户管理器，或注销后需要继续跑任务，管理员可只为提交账号启用 linger（如 `sudo loginctl enable-linger xflops`）。当 SSH 未设置 `XDG_RUNTIME_DIR` 时，CLI 会尝试使用该账号的 `/run/user/<UID>`；这不能代替启动用户管理器。`deploy` 中使用 `HwHiAiUser` 组作为默认。

socket 由 systemd 管理；普通用户不能启动官方 daemon。`/run/npu-lock/` 下的锁和 SQLite 由 daemon 管理，跨 daemon 重启保留，整机重启后重新建立。**运行中不要删除、替换这里的文件。**

## 使用

```bash
npu-lock run --devices 0,2 --name alice/llama-eval --estimate 2h30m -- python eval.py
npu-lock run --devices 1 --name interactive-test --estimate 30m -- bash
npu-lock status
sudo npu-lock purge --devices 2
```

- **`run`**：显式选择所有卡；冲突不排队，回滚本次占卡，不跑命令（退出码 `75`）。任务名称和正的预计时长必填；时长仅展示，不会超时终止或解锁。任务以提交账号执行，保留调用的工作目录、参数和环境。工具自身错误通常返回 `125`；正常执行透传命令退出码。
- **生命周期**：每次运行的内部监督进程留在任务 cgroup 中，等训练命令及其后代（包括普通 detach 的 worker）都退出。systemd 持锁；如果监督进程被强杀，systemd 清理整组，daemon 确认分组已空且锁可重新取得后才重新发卡。SSH 断开、CLI 收到 `SIGHUP` 或被 `SIGKILL` 时，`npu-lock` 不会主动停止任务；如果仍有 worker，继续占卡。对 CLI 发 `SIGTERM` 可请求停止整个任务；交互模式下 `Ctrl+C` 会由终端发给前台命令。不覆盖自己移出 cgroup 或交给另一个服务的进程。
- **`status`**：显示每张纳管卡的 `FREE`、`BUSY` 或 `BLOCKED`，以及任务名、UTC 开始时间、预计时长，能定位时显示 UID、systemd 服务名和停发原因。重定向或设置 `NO_COLOR` 时不输出颜色。
- **`purge`**：只接受 root 客户端，必须在终端预览并输入 `yes`（预览最多有效 60 秒）。选择多卡任务中的任一卡，会预览并请求停止整个任务。预览失效时重新查询，不按卡号去停止后来者；绝不处理未登记的进程，也不强制解锁。停止请求发出后，用 `status` 等待卡恢复。

## 恢复与验收

`sudo systemctl restart npu-lock.service` 只重启 daemon，不停止任务。daemon 会重新核对登记、systemd 和 `flock`；异常卡停发，能确认任务结束且锁已释放后自动恢复。注册库不可用时会停发全部纳管卡，`journalctl -u npu-lock.service` 可查看原因；不要靠删除状态库或锁文件来恢复。

```bash
cargo test --locked
# 部署后，以普通用户在 0、2 为空闲测试卡且 99 未纳管时运行；不需要实际 NPU 工作负载。
python3 tests/systemd.py /usr/local/bin/npu-lock
```

集成测试覆盖主命令先退出、前台 CLI 被杀、内部监督进程被杀时的占卡与回收。上线前还应在目标 cgroup v1 主机验证：任务运行中用 `systemctl kill --kill-who=main --signal=SIGKILL npu-lock.service` 模拟 daemon 崩溃，确认自动重启后仍报告原占用任务；随后结束最后一个 worker，确认卡自动变为 `FREE`。用测试任务预览 `purge`，让它结束并由另一任务接手后再确认，确认旧预览不会停掉新任务；再用新的预览测试正常清退。

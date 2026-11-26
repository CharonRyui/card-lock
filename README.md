# npu-lock

昇腾 NPU 的单机协作锁。同一个 Rust 二进制提供 `run`、`status` 和管理员 `purge`；systemd 按需启动 root daemon。daemon 只登记和分配，**不执行用户命令**；命令由提交账号的 systemd 用户管理器启动。这是协作锁，不限制系统级设备访问权限；`FREE` 表示锁可分配，不代表卡上一定没有进程。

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

升级本版本后重启 `npu-lock.service`，使客户端和 daemon 使用同一版协议。

socket 由 systemd 管理；普通用户不能启动官方 daemon。`/run/npu-lock/` 下的锁和 SQLite 由 daemon 管理，跨 daemon 重启保留，整机重启后重新建立。**运行中不要删除、替换这里的文件。**

## 使用

```bash
npu-lock run --devices 0,2 --name alice/llama-eval --estimate 2h30m -- python eval.py
ASCEND_RT_VISIBLE_DEVICES=2,3,5 npu-lock run -c 2 --wait -n alice/train -t 4h -- python train.py
npu-lock run --devices 1 --name interactive-test --estimate 30m -- bash
npu-lock status
sudo npu-lock purge --devices 2
```

- **`run`**：`--devices/-d IDS` 和 `--count/-c N` 必须二选一。两种方式都一次性拿齐锁才执行；不加 `--wait` 时，卡暂不可用返回 `75`。任务名称和正的预计时长必填；时长仅展示，不限制运行。任务以提交账号执行，保留工作目录、参数和环境（`--count` 的设备环境除外）。工具自身错误通常返回 `125`；正常执行透传命令退出码。
- **`--devices` / `--count`**：`--devices` 按宿主机卡号锁卡，不修改设备环境变量。`--count` 从可见且纳管的空闲卡中随机选 N 张；未设置 `ASCEND_RT_VISIBLE_DEVICES` 时，所有纳管卡都可参与。变量为空、格式无效或候选总数不足会直接报错。命令收到 `ASCEND_RT_VISIBLE_DEVICES` 和 `NPU_LOCK_ALLOCATED_DEVICES`，值都是实际分配的宿主机卡号（升序、逗号分隔）。例如只分到宿主机 5 号卡时，CANN 应用用进程内索引 `0` 访问；`status`、`--devices` 和 `purge` 仍用宿主机卡号。
- **`--wait`**：两种选卡方式都可以不限时等待。前台轮询是否可分配，提交时如果被抢先就继续等。不排队、不预留卡，也不保证先到先得。等卡时可用 `Ctrl+C` 或断开 SSH 取消，已准许启动的任务沿用原生命周期。配置或 daemon 错误不重试，用户命令返回 `75` 也不会被重跑。
- **生命周期**：每次运行的内部监督进程留在任务 cgroup 中，等训练命令及其后代（包括普通 detach 的 worker）都退出。systemd 持锁；如果监督进程被强杀，systemd 清理整组，daemon 确认分组已空且锁可重新取得后才重新发卡。SSH 断开、CLI 收到 `SIGHUP` 或被 `SIGKILL` 时，`npu-lock` 不会主动停止任务；如果仍有 worker，继续占卡。对 CLI 发 `SIGTERM` 可请求停止整个任务；交互模式下 `Ctrl+C` 会由终端发给前台命令。不覆盖自己移出 cgroup 或交给另一个服务的进程。
- **`status`**：显示每张纳管卡的 `FREE`、`BUSY` 或 `BLOCKED`，以及任务名、UTC 开始时间、预计时长，能定位时显示 UID、systemd 服务名和停发原因。重定向或设置 `NO_COLOR` 时不输出颜色。
- **`purge`**：只接受 root 客户端，必须在终端预览并输入 `yes`（预览最多有效 60 秒）。选择多卡任务中的任一卡，会预览并请求停止整个任务。预览失效时重新查询，不按卡号去停止后来者；绝不处理未登记的进程，也不强制解锁。停止请求发出后，用 `status` 等待卡恢复。

## 在 Apptainer 中运行任务

如果每个任务可以启动自己的容器，在**宿主机**上运行 `npu-lock`，把 Apptainer 启动脚本作为任务命令。这样宿主机的 systemd 用户管理器负责启动和跟踪整个容器任务，容器不需要绑定 `npu-lock` 二进制或 `/run/npu-lock/control.sock`。

```bash
# ./apptainer-shell 是宿主机上的容器启动脚本，接受要在容器内执行的命令。
npu-lock run -c 2 --wait -n alice/train -t 4h -- ./apptainer-shell python train.py
npu-lock status  # 也在宿主机执行
```

如果启动脚本用 `env -i` 清空环境，`--count` 分配的卡号也会被清掉。先构造下面的数组，再把 `"${npu_env[@]}"` 加到 `exec env -i ... apptainer exec ...` 中，放在 `apptainer` 命令名之前：

```bash
npu_env=()
for key in ASCEND_RT_VISIBLE_DEVICES NPU_LOCK_ALLOCATED_DEVICES; do
    if [[ -v $key ]]; then
        npu_env+=("APPTAINERENV_${key}=${!key}")
    fi
done
```

对于**常驻容器**，仅绑定二进制和控制 socket 不足以支持容器内的 `run`：任务仍由宿主机的 systemd 用户管理器启动，不会自动进入调用者的容器。`apptainer exec instance://…` 也可能把任务移入实例自己的 cgroup，脱离 `npu-lock` 跟踪任务退出所用的 cgroup。接入已有容器时，必须保证任务及其后代留在 `npu-lock` 创建的任务 cgroup 中。

如果容器内报 `official socket is not owned by root`，这不是在检查 socket 文件的属主，而是在检查 Unix socket 对端的 UID。使用 `--userns` 时，如果宿主机 UID 0 未映射到容器，对端就会显示为溢出 UID（通常是 `65534`）；只读绑定不会改变这个结果。保留校验，不要把溢出 UID 当成 root。

## 恢复与验收

`sudo systemctl restart npu-lock.service` 只重启 daemon，不停止任务。daemon 会重新核对登记、systemd 和 `flock`；异常卡停发，能确认任务结束且锁已释放后自动恢复。注册库不可用时会停发全部纳管卡，`journalctl -u npu-lock.service` 可查看原因；不要靠删除状态库或锁文件来恢复。

```bash
cargo test --locked
# 部署后，以普通用户在 0、2 为空闲测试卡且 99 未纳管时运行；不需要实际 NPU 工作负载。
python3 tests/systemd.py /usr/local/bin/npu-lock
```

集成测试覆盖随机分配的可见范围、等卡与取消、主命令先退出、前台 CLI 被杀、内部监督进程被杀时的占卡与回收。上线前还应在目标 cgroup v1 主机验证：任务运行中用 `systemctl kill --kill-who=main --signal=SIGKILL npu-lock.service` 模拟 daemon 崩溃，确认自动重启后仍报告原占用任务；随后结束最后一个 worker，确认卡自动变为 `FREE`。用测试任务预览 `purge`，让它结束并由另一任务接手后再确认，确认旧预览不会停掉新任务；再用新的预览测试正常清退。

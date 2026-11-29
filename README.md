# card-lock

加速卡的单机协作锁，不依赖特定厂商的驱动或设备节点。同一个 Rust 二进制提供 `run`、`status` 和管理员 `purge`；systemd 按需启动 root daemon。客户端在当前环境中启动命令；宿主机 daemon 管理分卡和独立任务 cgroup（用于追踪和清理进程），**不执行用户命令**。这是协作锁，不限制系统级设备访问权限；`FREE` 表示锁可分配，不代表卡上一定没有进程。

## 部署

目标机需要 Linux、systemd **249+**（不依赖 `ExitType=cgroup`）。仅 cgroup v1 的新任务需要可用的 systemd 用户管理器。cgroup v1 要求目标系统仍启用 legacy 层级；上游 systemd 258 已移除 cgroup v1 支持。先检查 `systemctl --version`，并在目标机验收。

每个二进制只包含一个 cgroup 后端：Cargo 默认启用 `cgroup-v2`；要构建 v1，请使用 `--no-default-features --features cgroup-v1`。同时启用或同时禁用两个后端会报构建错误。daemon 启动时检查所选层级是否可用，不会回退到另一版本。宿主机与容器内的客户端建议使用同一构建产物。切换后端前，请先暂停提交并排空现有任务。

ARM64 构建机需要 Rust 1.85+、Zig 和 `cargo-zigbuild`。直接从 Cargo 交叉编译，生成静态链接的 Linux ARM64 二进制：

```bash
cargo install cargo-zigbuild --locked  # 已安装可跳过
rustup target add aarch64-unknown-linux-musl
cargo zigbuild --release --locked --target aarch64-unknown-linux-musl
```

上述命令构建 v2。也可以用 `just build-ascend cgroup-v1` 或 `just build-ascend cgroup-v2` 选择后端并设置昇腾可见设备变量的默认值；`just build-nvidia` 同样接受后端参数，省略时默认为 v2。两种后端的产物分别位于各自的 `target/<vendor>/<cgroup-feature>/` 目录。

使用上面的 Cargo 命令时，把 `target/aarch64-unknown-linux-musl/release/card-lock` 和 `deploy/` 复制到目标机，再执行：

```bash
getent group card-lock >/dev/null || sudo groupadd --system card-lock
sudo install -o root -g root -m 0755 ./card-lock /usr/local/bin/card-lock
sudo install -o root -g root -m 0644 deploy/card-lock.{socket,service} /etc/systemd/system/
sudo install -o root -g root -m 0644 deploy/card-lock.conf /etc/card-lock.conf
sudoedit /etc/card-lock.conf  # CARD_LOCK_DEVICES 改成实际纳管卡号
sudo usermod -aG card-lock <提交账号>
sudo systemctl daemon-reload
sudo systemctl enable --now card-lock.socket
```

socket 默认使用 `card-lock` 组。如需使用站点自定义组，可用 `sudo systemctl edit card-lock.socket` 设置：

```ini
[Socket]
SocketGroup=accelerator-users
```

提交账号加入所选组后需要重新登录。仅在实际更换组时，安排维护窗口停止 `card-lock.socket` 和 `card-lock.service`，再启动 `card-lock.socket`；重建的 socket 需要在旧容器中重新挂载。用普通用户执行 `systemctl --user show -p Version --value`、`card-lock status` 验证。如果 SSH 未启动用户管理器，或注销后需要继续跑任务，管理员可为提交账号启用 linger（如 `sudo loginctl enable-linger xflops`）。

**从改名前的版本迁移时，不要让两套 daemon 同时管理同一批卡。** 两套部署使用独立的 socket、锁文件和登记库。先暂停提交并等旧任务排空，再停用旧 socket 和服务；按上面步骤安装新单元，将实际纳管卡号复制到 `CARD_LOCK_DEVICES`，并更新容器挂载和调用脚本。

socket 由 systemd 管理；普通用户不能启动官方 daemon。`/run/card-lock/` 下的锁和 SQLite 由 daemon 管理，跨 daemon 重启保留，整机重启后重新建立。**运行中不要删除、替换这里的文件。**

## 使用

```bash
card-lock run --devices 0,2 --name alice/llama-eval --estimate 2h30m -- python eval.py
# 使用 --count 启动训练前，请按下文配置可见设备变量。
card-lock run -c 2 --wait -n alice/train -t 4h -- python train.py
card-lock run --devices 1 --name interactive-test --estimate 30m -- bash
card-lock status
sudo card-lock purge --devices 2
```

- **`run`**：`--devices/-d IDS` 和 `--count/-c N` 必须二选一。两种方式都一次性拿齐锁才执行，并在执行前向 stderr 输出 `[STARTING]` 和实际分配的宿主机卡号。不加 `--wait` 时，卡暂不可用返回 `75`。任务名称和正的预计时长必填；时长仅展示，不限制运行。任务以提交账号执行，保留工作目录、参数和环境（`--count` 的设备环境除外）。工具自身错误通常返回 `125`；正常执行透传命令退出码。
- **`--devices` / `--count`**：`--devices` 按宿主机卡号锁卡，不修改设备环境变量。`--count` 从可见且纳管的空闲卡中随机选 N 张，并以 `CARD_LOCK_ALLOCATED_DEVICES` 告知命令分配结果（升序、逗号分隔的宿主机卡号）。可见设备的读取和设置见下文。
- **`--wait`**：两种选卡方式都可以不限时等待。首次等待和缺卡情况变化时向 stderr 输出提示：`--count` 显示还差几张卡，`--devices` 列出暂不可用的宿主机卡号。提交时如果被抢先，限频输出重试提示后继续等。等待、重试和启动提示在交互终端用颜色区分状态，重定向 stderr、设置 `NO_COLOR` 或使用 `TERM=dumb` 时为纯文本。不排队、不预留卡，也不保证先到先得。等卡时可用 `Ctrl+C` 或断开 SSH 取消，已准许启动的任务沿用原生命周期。客户端连到旧版 daemon 时，`--devices` 只能显示第一张不可用的卡。配置或 daemon 错误不重试，用户命令返回 `75` 也不会被重跑。
- **生命周期**：每次运行的内部监督进程留在任务 cgroup 中，等训练命令及其后代（包括普通 detach 的 worker）都退出。daemon 持锁并持久化登记。监督进程被强杀时，仍在任务组中的后代继续占卡，直到整组变空或由管理员清退。SSH 断开、CLI 收到 `SIGHUP` 或被 `SIGKILL` 时，`card-lock` 不会主动停止任务；如果仍有 worker，继续占卡。对 CLI 发 `SIGTERM` 可请求停止整个任务；交互模式下 `Ctrl+C` 会由终端发给前台命令。不覆盖自己移出 cgroup 或交给另一个服务的进程。
- **`status`**：显示每张纳管卡的 `FREE`、`BUSY` 或 `BLOCKED`，以及任务名、UTC 开始时间、预计时长，能定位时显示 UID、任务组名和停发原因。重定向或设置 `NO_COLOR` 时不输出颜色。
- **`purge`**：只接受 root 客户端，必须在终端预览并输入 `yes`（预览最多有效 60 秒）。选择多卡任务中的任一卡，会预览并请求停止整个任务。预览失效时重新查询，不按卡号去停止后来者；绝不处理未登记的进程，也不强制解锁。停止请求发出后，用 `status` 等待卡恢复。

## 配置可见设备变量

构建时可以用 `CARD_LOCK_DEFAULT_VISIBLE_DEVICES_ENV` 指定 `run -c` 默认联动的运行时变量**名字**。例如 NVIDIA 的数字编号与纳管卡号一致时：

```bash
CARD_LOCK_DEFAULT_VISIBLE_DEVICES_ENV=CUDA_VISIBLE_DEVICES \
    cargo zigbuild --release --locked --target aarch64-unknown-linux-musl
```

昇腾可以改用 `ASCEND_RT_VISIBLE_DEVICES`，前提同样是数字编号一致。`card-lock --help` 和 `card-lock run --help` 都会显示当前二进制的内置默认值。构建后不必再指定变量名，只需按需限定候选卡：

```bash
CUDA_VISIBLE_DEVICES=0,2 card-lock run -c 1 -n alice/train -t 2h -- python train.py
```

`--count` 读取所选变量作为候选列表，再把分配的卡号写回**子命令**的同名变量。该变量未设置时，所有纳管卡都可参与；已设置但为空、不是逗号分隔的数字卡号，或候选总数不足时会报错。UUID、MIG 标识和容器与宿主机卡号之间的转换不在此配置的范围内。AMD 可根据运行时选用 `ROCR_VISIBLE_DEVICES` 等变量，前提同样是编号一致。

运行时仍可用 `CARD_LOCK_VISIBLE_DEVICES_ENV` 覆盖内置值（在容器里调用就在容器里设），显式设为空则禁用联动。构建时未指定默认值（或设为空），且运行时没有覆盖，也不联动：所有纳管卡都可参与，子命令仍收到 `CARD_LOCK_ALLOCATED_DEVICES`，已有可见设备变量保持原样，由调用方自行确保命令只使用分到的卡。`run -d` 不受此配置影响。

## 在常驻 Apptainer 中运行任务

用原来的方式启动容器，在已有的设备和驱动挂载之外，添加以下两个挂载：

```bash
--bind /usr/local/bin/card-lock:/usr/bin/card-lock:ro \
--bind /run/card-lock/control.sock:/run/card-lock/control.sock:ro
```

然后在同一个容器里运行（`run -c` 的可见设备变量按上文配置）：

```bash
card-lock status
card-lock run -c 2 --wait -n alice/train -t 4h -- python train.py
```

不需要命名实例、预建 cgroup、挂载 `/run/user/<UID>`，也不要求二进制在容器内外同路径。仅 v1 任务要求宿主机为提交账号运行 systemd 用户管理器；容器进程必须能访问控制 socket。rootless 容器里宿主机 UID 0 可能显示为溢出 UID，此时客户端信任**单独只读挂载的官方 socket**，请不要替换成其他来源。重启 `card-lock.socket` 或替换二进制可能使旧容器的文件挂载指向旧 inode；升级后请重新挂载或重启容器。

cgroup v2 上，宿主机 daemon 在监督进程的原组下面创建任务子组。前台 CLI 不搬组，任务及后代继续共享原组的 CPU、内存等限额。容器不需要 cgroup 写权限或提权。宿主机须允许 daemon 在原组建组、迁移成员，并按内核文件句柄重新打开任务组（用于重启恢复和清退）。失败不会回退到容器外的 scope。新版 daemon 可用 `SO_PEERPIDFD` 识别监督进程；缺少它时使用 `pidfd_open` 和带发送者凭据的握手，此时须同步更新客户端。v2 清退使用 `cgroup.kill`（上游 Linux 5.14 起），直接终止整棵任务子树；没有此接口时清退会明确报错，不按数字 PID 杀进程。

写入 `cgroup.procs` 只能使用数字 PID；监督进程恰在写前退出时仍有误迁其他进程的窗口。若入组核验失败，训练不放行、释放本次预留锁，journal 记录 warning；不自动搬回或杀进程。非空异常组不参与 purge，等组变空才尝试删除。若被误迁者原属另一容器，其实际限额和后续由哪个容器清理都可能改变。

## 任务日志

```bash
sudo journalctl -u card-lock.service -g '^card-lock task ' -o cat
```

每条任务日志以 `card-lock task ` 开头，后接一条 JSON 记录，包含任务 ID、名称、提交 UID 和本次分配的全部卡号。同一次分配的事件可用 `task_id` 关联：

- `allocated`：锁已取得并写入登记库；不代表用户命令已启动。
- `released`：daemon 已确认任务组退出，移除登记并释放锁。重启恢复后仍可记录释放事件，但不会重记分配。
- `stop_requested` / `stop_request_failed`：停止请求已发出或发送失败；`source` 区分任务所有者（`owner`）和管理员清退（`purge`）。发出停止请求不代表锁已释放。

任务日志不记录用户命令、环境或退出码，也不记录等卡轮询。日志尽力写入，保留期限由 systemd journal 配置决定；分卡恢复仍以登记库为准。

## 恢复与验收

`sudo systemctl restart card-lock.service` 只重启 daemon，不停止任务。daemon 恢复登记后重新取得 `flock`。只要登记还在，即使 daemon 崩溃期间内核锁已经释放，也不会重新分配给其他任务；只有确认任务组已退出，才删除登记并释放锁。注册库不可用时会停发全部纳管卡，`journalctl -u card-lock.service` 可查看原因；不要靠删除状态库或锁文件来恢复。

```bash
cargo test --locked  # cgroup v2
cargo test --locked --no-default-features --features cgroup-v1
# 部署后，以普通用户在 0、2 为空闲测试卡且 99 未纳管时运行；不需要实际加速卡工作负载。
python3 tests/systemd.py /usr/local/bin/card-lock
# 用同一个容器跑两个任务，检查工作目录、环境和命名空间；指定一张空闲测试卡。
bash tests/apptainer.sh /path/to/image.sif 2
```

集成测试覆盖随机分配的可见范围、等卡与取消、主命令先退出、前台 CLI 被杀、内部监督进程被杀时的占卡与回收。上线前还应在目标 cgroup v1 主机验证：任务运行中用 `systemctl kill --kill-who=main --signal=SIGKILL card-lock.service` 模拟 daemon 崩溃，确认自动重启后仍报告原占用任务；随后结束最后一个 worker，确认卡自动变为 `FREE`。用测试任务预览 `purge`，让它结束并由另一任务接手后再确认，确认旧预览不会停掉新任务；再用新的预览测试正常清退。

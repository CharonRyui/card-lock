# npu-lock

昇腾 NPU 的单机协作锁。用户显式选择宿主机卡号；工具不探测 NPU、不修改设备可见性、不阻止其他程序直接用卡，也没有自动杀无锁进程的 daemon。

## 安装

需要 Linux、systemd **250 或以上**（需要 `ExitType=cgroup`），以及可用的 systemd 用户管理器。cgroup v1 还要求目标的 systemd/内核保留并正确启用 legacy 层级；上游 systemd 258 已移除 cgroup v1 支持。可先执行 `systemctl --user show -p Version --value`，再按下文在目标主机验收。

```bash
cargo build --release --locked
# 管理员将 target/release/npu-lock 安装到 /usr/local/bin/npu-lock
```

管理员创建 `npu-lock` 用户组，将参与用户加入组，并在**每次开机**预建锁文件（`/run` 通常是临时文件系统）。例如将下面配置保存为 `/etc/tmpfiles.d/npu-lock.conf`，按机器实际卡号增减条目，再由管理员执行 `systemd-tmpfiles --create /etc/tmpfiles.d/npu-lock.conf`：

```text
d /run/npu-lock               0755 root root     -
f /run/npu-lock/metadata.lock 0644 root root     -
f /run/npu-lock/npu-0.lock    0664 root npu-lock -
f /run/npu-lock/npu-1.lock    0664 root npu-lock -
f /run/npu-lock/npu-2.lock    0664 root npu-lock -
```

加入组后，重新登录，并确保 systemd **用户管理器**也已获得新组权限（必要时由管理员重启该用户的管理器，注意会影响已有任务）。每台主机上的参与者必须共用同一套本地锁文件。运行中不要删除或替换它们。`NPU_LOCK_DIR` 可指定另外一个绝对路径，主要用于独立测试。

## 使用

```bash
npu-lock run --devices 0,2 --name llama-eval --estimate 2h30m -- python eval.py
npu-lock run --devices 1 --name interactive-test --estimate 30m -- bash
```

- `--estimate` 必填，接受正时长，例如 `30m`、`2h30m`、`1d`；不超时、不杀进程、不提前放锁。
- 有卡被占用时不排队，不执行命令，归还此次已拿到的卡。冲突输出包含卡号、占用任务名称、占卡开始时间（UTC）和预计时长，退出码为 `75`。文件内容仅用于提示，以 `flock` 的结果为准。
- 正常执行时返回任务的退出码；任务因信号退出时，具体退出码由 `systemd-run` 决定。工具自身错误通常返回 `125`。
- 每次运行由 systemd 建立独立 cgroup（任务进程分组）。主进程退出、普通双重 fork、`setsid()` 都不会让仍在本 cgroup 的 worker 提前放卡；调用端被 `SIGKILL` 也不直接释放锁。主动停止任务可向调用端发 `SIGTERM`，或用 `systemctl --user list-units 'npu-lock-*'` 找到对应任务后执行 `systemctl --user stop <unit>`。交互模式下，`Ctrl+C` 由终端发给前台命令；要取消整个任务可用上述停止方式。
- 不保证覆盖主动迁移到其他 cgroup、委托给另一个服务的进程，或 systemd 用户管理器本身异常退出。若任务必须在注销后继续运行，需要系统管理员按部署策略设置用户管理器的 linger（注销后继续运行）。

## 验收

```bash
cargo test --locked
cargo build --locked
python3 tests/systemd.py target/debug/npu-lock
```

集成测试用临时锁文件，不需要真卡或 root。它覆盖多卡冲突回滚、预计时间过后仍持锁、任务主进程和调用端被 `SIGKILL` 后仍等待已 detach 的 worker 退出，以及主动停止。上线前在目标 **cgroup v1** 节点执行同一测试，尤其检查最后一个 worker 退出后 systemd 是否及时释放锁。

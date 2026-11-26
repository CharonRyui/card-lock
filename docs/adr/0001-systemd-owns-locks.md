# 由 systemd 持有占卡锁

仅由 CLI 或任务启动器持锁，可能在它被 `SIGKILL` 后、已 detach 的 worker 退出前放卡。我们为每个占卡任务创建独立的临时 systemd 服务，以 `ExitType=cgroup` 跟踪任务，确认 systemd 的文件描述符存储已接收全部锁后才执行命令。代价是依赖 systemd 用户管理器，但不需要常驻的 `card-lock` 进程，也不需要依赖目标进程继承锁文件描述符。

任务结束的判断方式后续由 [ADR 0003](0003-supervise-task-descendants.md) 更新；由 systemd 持锁的决定不变。

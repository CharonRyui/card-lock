# 统一登记，保留 systemd 的锁生命周期

daemon 用 SQLite 集中登记，并在交付内核锁之前记录任务的 systemd invocation（一次具体的服务运行）；提交者自己的 systemd 服务收到锁后，须完成核对和确认才执行命令。这样 daemon 崩溃只会中断新的分配，不会释放现有任务持有的锁；恢复时只自动清理已确认结束且锁已释放的任务，清退只停止预览中的 invocation。
